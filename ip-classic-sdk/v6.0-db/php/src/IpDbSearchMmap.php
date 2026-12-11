<?php

/**
 * qqzeng-ip 6.0 (.db) PHP 版 —— mmap 零拷贝加速器（可选层）
 *
 * 本文件只在 **PHP >= 7.4 且 ffi.enable 允许** 时被 IpDbSearch::selectClass()
 * 条件加载；老版本 PHP（5.4~7.3）或 FFI 关闭的环境根本不会 parse 这个文件，
 * 因此主文件可以保持 5.4 语法，而这里放手用现代特性 —— 低端与高端互不牺牲。
 *
 * 与缓冲模式的区别只有"字节从哪来"：
 *   - 缓冲模式：file_get_contents 读 33MB 进 PHP 字符串，ord() 取字节
 *   - mmap 模式：mmap 映射文件，按需缺页，只触碰真正读到的页
 *
 * 实测（33.2MB 全球旗舰版 / PHP 8.6）：
 *   加载 2.15ms（缓冲模式 5.6ms）、常驻 6.0MB（缓冲模式 37.2MB）、
 *   查询 2.4M QPS（缓冲模式 3.5M QPS）。
 * 真正的价值在慢盘：一次查询只触碰约 17 个节点（≈70KB），**根本不需要读那 33MB**。
 *
 * 前置条件（缺一即自动回退到缓冲模式，不报错）：
 *   1. PHP >= 7.4 且 extension_loaded('ffi')
 *   2. ffi.enable = 1 / On / true（`preload` 时普通脚本不能调 FFI::cdef）
 *   3. 同目录存在 `<db>.qidx`（否则建偏移表要扫 16MB，mmap 就没意义了）
 *
 * 安全：
 *   - 所有读操作前都做边界检查；结构体声明长度 = 文件长度，越界读会抛错而非越界访问
 *   - 一级索引 65536 项在加载期全量校验（与缓冲模式同一段代码）
 *   - 文件在映射期间被截断会 SIGBUS —— 与任何 mmap 读取器（含 QzdbReader）同一风险，
 *     部署时请勿在服务运行中替换 db 文件（应先写临时文件再 rename）
 */

namespace Qqzeng\Ip;

class IpDbSearchMmap extends IpDbSearch
{
    /** @var \FFI libc 句柄 */
    private $ffi;

    /** @var \FFI\CData|null 映射基址（void*） */
    private $raw;

    /** @var \FFI\CData|null 映射视图（struct { uint8_t d[N]; }*） */
    private $st;

    /**
     * 覆盖加载入口：先尝试 mmap，失败则退回父类的缓冲加载。
     */
    protected function init($dbPath, $strict)
    {
        if (!$strict && $this->openMmap($dbPath)) {
            return;
        }
        parent::init($dbPath, $strict);
    }

    /**
     * 建立映射并填充 first / offsets。
     * 任何一步不满足条件都返回 false（由父类走缓冲模式），绝不半途而废。
     */
    private function openMmap($dbPath)
    {
        if (!is_file($dbPath)) {
            return false;
        }
        $len = @filesize($dbPath);
        if ($len === false || $len < self::INDEX_START_INDEX) {
            return false;
        }
        $len = (int) $len;

        $fd = -1;
        try {
            $this->ffi = \FFI::cdef(
                "int open(const char *path, int flags);\n"
                . "int close(int fd);\n"
                . "void *mmap(void *addr, size_t len, int prot, int flags, int fd, int64_t off);\n"
                . "int munmap(void *addr, size_t len);\n",
                null
            );
            $fd = $this->ffi->open($dbPath, 0 /* O_RDONLY */);
            if ($fd < 0) {
                return false;
            }
            $raw = $this->ffi->mmap(null, $len, 1 /* PROT_READ */, 2 /* MAP_PRIVATE */, $fd, 0);
            $this->ffi->close($fd);
            $fd = -1;
        } catch (\Throwable $e) {
            if ($fd >= 0 && $this->ffi !== null) {
                @$this->ffi->close($fd);
            }
            return false;
        }
        if ($raw === null) {
            return false;
        }
        // MAP_FAILED == (void*)-1
        $addr = $this->ffi->cast('intptr_t', $raw);
        if ($addr->cdata === -1) {
            return false;
        }

        try {
            // 视图长度 = 文件长度，作为天然的越界保护
            $st = $this->ffi->cast('struct { uint8_t d[' . $len . ']; }*', $raw);
            $nodeCount = (int) $st->d[0] | ((int) $st->d[1] << 8)
                | ((int) $st->d[2] << 16) | ((int) $st->d[3] << 24);
        } catch (\Throwable $e) {
            @$this->ffi->munmap($raw, $len);
            return false;
        }
        if ($nodeCount <= 0) {
            @$this->ffi->munmap($raw, $len);
            return false;
        }
        $stringBase = self::INDEX_START_INDEX + $nodeCount * 6;
        if ($stringBase > $len) {
            @$this->ffi->munmap($raw, $len);
            return false;
        }

        $this->raw = $raw;
        $this->st = $st;
        $this->dataLen = $len;
        $this->nodeBase = self::INDEX_START_INDEX;
        $this->stringBase = $stringBase;
        $this->nodeCount = $nodeCount;

        // 偏移表必须来自 .qidx（没有就回退，见类注释第 3 条）
        if (!$this->loadQidx($dbPath)) {
            @$this->ffi->munmap($raw, $len);
            $this->st = null;
            $this->raw = null;
            return false;
        }

        // 一级索引：只拷 196KB，复用父类的构建 + 校验逻辑
        try {
            $this->data = \FFI::string(\FFI::addr($st->d[0]), self::FIRST_BASE + 65536 * 3);
            $this->buildFirst();
        } catch (\Throwable $e) {
            @$this->ffi->munmap($raw, $len);
            $this->st = null;
            $this->raw = null;
            $this->first = null;
            return false;
        }
        return true;
    }

    /**
     * 查询热路径：字节来自映射内存，语义与父类完全一致。
     */
    protected function findParts($prefix, $suffix)
    {
        if ($this->st === null) {
            return parent::findParts($prefix, $suffix);
        }
        $st = $this->st;
        $record = $this->first[$prefix];
        $base = $this->nodeBase;
        $limit = $this->stringBase;
        $hops = 0;
        while (($record & self::END_MASK) === 0) {
            if ($hops >= 16) {
                return '';
            }
            $hops++;
            $o = $base + $record * 6 + (($suffix >> 15) & 1) * 3;
            if ($o + 2 >= $limit) {
                return '';
            }
            $record = ((int) $st->d[$o] << 16) | ((int) $st->d[$o + 1] << 8) | (int) $st->d[$o + 2];
            $suffix = ($suffix << 1) & 0xFFFF;
        }
        $index = $record & self::COMPL_MASK;
        if ($index >= $this->stringCount) {
            return '';
        }
        $pair = unpack('V2', $this->offsets, $index * 8);
        // 越界防护：坏/篡改的 .qidx 可能给出 file 外的偏移，FFI 越界读会直接崩进程
        if ($pair[2] <= $pair[1] || $pair[1] < $limit || $pair[2] > $this->dataLen) {
            return '';
        }
        return \FFI::string(\FFI::addr($st->d[$pair[1]]), $pair[2] - $pair[1]);
    }

    /** 当前实例是否真的跑在 mmap 上（诊断用）。 */
    public function isMmap()
    {
        return $this->st !== null;
    }

    /** 释放 mmap 映射（防止常驻进程 resetPool 后泄漏虚拟内存）。 */
    public function __destruct()
    {
        if ($this->raw !== null && $this->ffi !== null) {
            @$this->ffi->munmap($this->raw, $this->dataLen);
            $this->raw = null;
            $this->st = null;
        }
    }
}
