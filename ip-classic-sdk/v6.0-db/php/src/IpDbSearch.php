<?php

/**
 * qqzeng-ip 6.0 (.db) 高性能解析 - PHP 版
 *
 * 兼容性: **PHP 5.4+ ~ 8.x**（单一文件，零扩展依赖）
 *   - 不使用标量类型声明 / 返回类型 / `declare(strict_types)`（PHP 7.0+ 才有）
 *   - 不使用 `...` 参数展开（5.6+）、`??`（7.0+）、`::class`（5.5+）、`finally`（5.5+）
 *   - 不依赖 ctype / filter 扩展（老主机常常裁剪），IP 解析全部手写
 *   - 不用 SplFixedArray（PHP 5.x 内部仍是 HashTable，内存反而更大）
 *
 * 文件结构 (UTF-8):
 *   文件头    4 字节: 节点数量 nodeCount (uint32 小端)
 *   一级索引  65536 条 x 3 字节 (大端 int24): IPv4 前 16 位 -> 节点号或叶子
 *   节点区    nodeCount x 6 字节 (每节点 2 个子指针, 各 3 字节大端 int24)
 *   字符串区  其余部分, '\t' 分隔的 UTF-8 结果串
 *   int24 最高位 (0x800000) 置位 = 叶子, 低 22 位为字符串下标;
 *   否则为节点区跳转下标。查询消耗 IP 后 16 位 (MSB first)。
 *
 * ============================================================================
 * 为什么是"惰性零预解析"（老 PHP 环境下唯一正确的取舍）
 * ============================================================================
 * PHP 是 share-nothing 的: FPM / CGI / mod_php 下每个请求都是全新执行环境,
 * 脚本从头跑。任何"加载期预处理"都要按请求重复付费。
 *
 * 历史版本把 291 万节点 (580 万子指针) 预解析成 SplFixedArray —— 这在 Go/Java
 * 那种常驻进程里是正确设计 (一次付费终身受益), 在 PHP 里却是每请求 335ms /
 * 155MB 的固定税。老版本 PHP 的 userland 循环还比 8.x 慢 1.5~2 倍, 加上共享
 * 主机 CPU 限速、冷页缓存、以及 155MB 峰值撞上 128MB memory_limit 后的换页,
 * 客户实测就到了 20 秒。
 *
 * 本版只保留一份原始文件字节, 查询时按字节偏移用 ord() 现算 int24:
 *   - 单次查询最多 16 跳, 每跳 3 次 ord() —— 实测 ~0.26µs, 与预解析版同量级
 *   - 单请求成本 ~15ms / 常驻 ~37MB（预解析版 335ms / 155MB）
 *
 * 唯一预解析的是 65536 项一级索引（约 1MB / 2ms）：便宜，且能在加载期挡住坏文件。
 * 字符串偏移表用 packed uint32（1.7MB），比 explode 成数组省 90% 内存。
 *
 * 可选加速: 若同目录存在 `<db>.qidx`（由 build_qidx.php 生成），
 * 偏移表直接从该文件读取, 跳过 21 万次 strpos 扫描, 加载再降到 ~5ms。
 * 文件不存在/版本不符时自动回退到现场构建, 不影响正确性。
 *
 * 兼容旧 API: IpDbSearch::getInstance()->find('1.2.3.4')
 *             IpDbSearch::fromPath($path) / fromBytes($bytes) / findUint($int)
 */

namespace Qqzeng\Ip;

class IpDbSearch
{
    /** @var array 同路径实例池（避免"循环里反复 fromPath"造成 N 倍加载） */
    private static $pool = array();

    /** @var IpDbSearch|null 默认路径单例 */
    private static $instance = null;

    /** @var string 原始文件字节（唯一的大对象，只读） */
    protected $data;

    /** @var int 文件总长度 */
    protected $dataLen;

    /** @var array 一级索引（65536 项 int，约 1MB） */
    protected $first;

    /** @var int 节点区起始 */
    protected $nodeBase;

    /** @var int 节点区结束（= 字符串区起始） */
    protected $stringBase;

    /** @var int */
    protected $nodeCount = 0;

    /** @var int */
    protected $stringCount = 0;

    /** @var string 字符串偏移表：每串 8 字节 [start:u32LE][end:u32LE]，绝对文件偏移 */
    protected $offsets = '';

    /** 一级索引区起始（固定 4） */
    const FIRST_BASE = 4;

    const INDEX_START_INDEX = 196612;   /* 0x30004 */
    const END_MASK = 8388608;           /* 0x800000 */
    const COMPL_MASK = 8388607;         /* 0x7FFFFF */
    const DB_FILE_NAME = 'qqzeng-ip-6.0-global.db';
    const QIDX_MAGIC = 'QZI1';

    /** @var bool 是否允许自动启用 mmap 加速器（高端环境） */
    private static $mmapEnabled = true;

    /** @var bool|null mmap 能力探测结果缓存 */
    private static $mmapSupported = null;

    /**
     * @param string|null $dbPath 数据库路径；null 自动探测
     * @param bool        $strict 是否在加载期做全量节点校验（O(节点数)，慢）
     */
    protected function __construct($dbPath = null, $strict = false)
    {
        if ($dbPath === null) {
            $dbPath = self::findDbPath();
            if ($dbPath === null) {
                throw new \RuntimeException('Fatal: Cannot find ' . self::DB_FILE_NAME);
            }
        }
        $this->init($dbPath, $strict);
    }

    /**
     * 加载入口（子类可覆盖：mmap 加速器就是在这里把"读 33MB"换成"mmap 不读"）。
     */
    protected function init($dbPath, $strict)
    {
        $data = @file_get_contents($dbPath);
        if ($data === false) {
            throw new \RuntimeException('Failed to read database file: ' . $dbPath);
        }
        $this->load($data, $dbPath, $strict);
    }

    /** 单例 (自动探测默认路径)。 */
    public static function getInstance()
    {
        if (self::$instance === null) {
            $path = self::findDbPath();
            if ($path === null) {
                throw new \RuntimeException('Fatal: Cannot find ' . self::DB_FILE_NAME);
            }
            self::$instance = self::fromPath($path);
        }
        return self::$instance;
    }

    /** 关闭 mmap 加速器（老环境排障 / 想固定走缓冲模式时用）。 */
    public static function disableMmap()
    {
        self::$mmapEnabled = false;
        self::$mmapSupported = null;
        self::resetPool();
    }

    /** 当前进程是否会尝试 mmap 加速（诊断用）。 */
    public static function mmapAvailable()
    {
        return self::$mmapEnabled && self::detectMmap();
    }

    /**
     * mmap 能力探测（只探测一次）。
     * 条件：PHP >= 7.4（FFI 稳定）+ ffi 扩展 + ffi.enable 允许脚本调用。
     * 注意 ffi.enable = preload 时普通脚本**不能**调 FFI::cdef，必须显式 true。
     */
    protected static function detectMmap()
    {
        if (self::$mmapSupported !== null) {
            return self::$mmapSupported;
        }
        $ok = false;
        if (PHP_VERSION_ID >= 70400 && extension_loaded('ffi')) {
            $v = strtolower((string) ini_get('ffi.enable'));
            if ($v === '1' || $v === 'on' || $v === 'true' || $v === 'yes') {
                $ok = true;
            }
        }
        self::$mmapSupported = $ok;
        return $ok;
    }

    /**
     * 按运行环境选择实现类：
     *   - 有 `.qidx` + PHP 7.4+ + FFI 可用  -> IpDbSearchMmap（零拷贝，不读 33MB）
     *   - 其余情况                          -> IpDbSearch（缓冲模式，PHP 5.4+ 通吃）
     * 两条路径查询结果逐字节一致（同一份 trie，同一套 16 跳 / 边界检查）。
     */
    protected static function selectClass($dbPath, $strict)
    {
        if ($strict) {
            return 'Qqzeng\\Ip\\IpDbSearch';   // 全量校验是离线场景，不折腾 mmap
        }
        if (!self::$mmapEnabled || !self::detectMmap()) {
            return 'Qqzeng\\Ip\\IpDbSearch';
        }
        if (!is_file($dbPath . '.qidx')) {
            return 'Qqzeng\\Ip\\IpDbSearch';   // 没有附带索引时 mmap 省不下偏移表扫描
        }
        $file = dirname(__FILE__) . '/IpDbSearchMmap.php';
        if (!is_file($file)) {
            return 'Qqzeng\\Ip\\IpDbSearch';
        }
        require_once $file;
        if (!class_exists('Qqzeng\\Ip\\IpDbSearchMmap', false)) {
            return 'Qqzeng\\Ip\\IpDbSearch';
        }
        return 'Qqzeng\\Ip\\IpDbSearchMmap';
    }

    /**
     * 指定路径构造。同一路径重复调用返回**同一个实例**（不重复读盘/解析）。
     *
     * 会按运行环境自动选实现：能用 mmap 就用 mmap，否则走缓冲模式。
     * 两条路径结果逐字节一致，调用方无需关心。
     *
     * @param string $dbPath
     * @param bool   $strict 加载期全量校验（默认关闭；离线校验请用 verify()）
     * @return IpDbSearch
     */
    public static function fromPath($dbPath, $strict = false)
    {
        $key = ($strict ? 'S:' : 'F:') . $dbPath;
        if (isset(self::$pool[$key])) {
            return self::$pool[$key];
        }
        $cls = self::selectClass($dbPath, $strict);
        $obj = new $cls($dbPath, $strict);
        self::$pool[$key] = $obj;
        return $obj;
    }

    /**
     * 强制使用 mmap 零拷贝模式；任何前置条件不满足都**抛异常**（不静默回退）。
     * 用于运维/压测时确认"我确实跑在 mmap 上"。
     *
     * @param string $dbPath
     * @return IpDbSearch
     */
    public static function fromPathMmap($dbPath)
    {
        $key = 'M:' . $dbPath;
        if (isset(self::$pool[$key])) {
            return self::$pool[$key];
        }
        if (!self::detectMmap()) {
            throw new \RuntimeException('mmap unavailable: PHP>=7.4 + ffi extension + ffi.enable=1 required');
        }
        if (!is_file($dbPath . '.qidx')) {
            throw new \RuntimeException('mmap requires ' . $dbPath . '.qidx (run: php build_qidx.php <db>)');
        }
        require_once dirname(__FILE__) . '/IpDbSearchMmap.php';
        $obj = new IpDbSearchMmap($dbPath, false);
        if (!$obj->isMmap()) {
            throw new \RuntimeException('mmap failed, fell back to buffer mode (check file/qidx integrity)');
        }
        self::$pool[$key] = $obj;
        return $obj;
    }

    /** 从内存字节流构造（不复用池，每次都是独立实例）。 */
    public static function fromBytes($bytes, $strict = false)
    {
        $ref = new \ReflectionClass('Qqzeng\\Ip\\IpDbSearch');
        $obj = $ref->newInstanceWithoutConstructor();
        $obj->load($bytes, null, $strict);
        return $obj;
    }

    /** 清空实例池（测试用）。 */
    public static function resetPool()
    {
        self::$pool = array();
        self::$instance = null;
    }

    /** 探测默认数据库路径 (脚本目录/当前目录/data/dada)。 */
    public static function findDbPath()
    {
        $name = self::DB_FILE_NAME;
        $dirs = array(
            dirname(__FILE__),
            getcwd(),
            dirname(__FILE__) . '/data',
            dirname(__FILE__) . '/../data',
            dirname(__FILE__) . '/../../data',
            getcwd() . '/data',
            getcwd() . '/../data',
            getcwd() . '/dada/全球旗舰版-202611',
            getcwd() . '/../dada/全球旗舰版-202611',
            getcwd() . '/../../dada/全球旗舰版-202611',
            getcwd() . '/../../../dada/全球旗舰版-202611',
        );
        foreach ($dirs as $d) {
            $p = $d . '/' . $name;
            if (is_file($p)) {
                return $p;
            }
        }
        return null;
    }

    protected function load($data, $dbPath, $strict = false)
    {
        $dataLen = strlen($data);
        if ($dataLen < self::INDEX_START_INDEX) {
            throw new \RuntimeException('Invalid database file size');
        }
        self::ensureMemory($dataLen);

        $nodeCount = ord($data[0]) | (ord($data[1]) << 8)
            | (ord($data[2]) << 16) | (ord($data[3]) << 24);
        if ($nodeCount <= 0) {
            throw new \RuntimeException('Invalid node count');
        }
        $stringBase = self::INDEX_START_INDEX + $nodeCount * 6;
        if ($stringBase > $dataLen) {
            throw new \RuntimeException('Node area exceeds file size');
        }

        $this->data = $data;
        $this->dataLen = $dataLen;
        $this->nodeBase = self::INDEX_START_INDEX;
        $this->stringBase = $stringBase;
        $this->nodeCount = $nodeCount;

        // 偏移表：优先读 .qidx 附带索引（跳过 21 万次 strpos），否则现场构建
        if ($dbPath === null || !$this->loadQidx($dbPath)) {
            $this->stringCount = substr_count($data, "\t", $stringBase) + 1;
            $this->buildOffsets();
        }

        $this->buildFirst();

        if ($strict) {
            $this->validateNodes();
        }
    }

    /**
     * 一级索引预解析 + 校验（65536 项，约 1MB / 2ms）。
     * 这是唯一值得预解析的部分：每次查询少 3 次 ord()，并能在加载期挡住坏文件。
     *
     * 为什么不用 unpack('C*', substr(...)) 一次解包：
     * 实测它只快 0.3 ms（1.87 vs 2.18 ms），却要多分配 196608 个 zval，
     * 峰值内存 +4 MB（缓冲 37→41 MB、mmap 6→10 MB）。内存是本 SDK 的核心卖点，
     * 0.3 ms 不值得拿 4 MB 去换 —— 33 MB 的文件读取本身就有 3 ms。
     */
    protected function buildFirst()
    {
        $d = $this->data;
        $nodeCount = $this->nodeCount;
        $stringCount = $this->stringCount;
        $first = array();
        for ($i = 0, $o = self::FIRST_BASE; $i < 65536; $i++, $o += 3) {
            $v = (ord($d[$o]) << 16) | (ord($d[$o + 1]) << 8) | ord($d[$o + 2]);
            if (($v & self::END_MASK) !== 0) {
                if (($v & self::COMPL_MASK) >= $stringCount) {
                    throw new \RuntimeException('Bad first-level index entry');
                }
            } elseif ($v >= $nodeCount) {
                throw new \RuntimeException('Bad first-level index entry');
            }
            $first[$i] = $v;
        }
        $this->first = $first;
    }

    /**
     * 字符串偏移表：packed u32 对（start, end，绝对文件偏移）。
     * 单遍 strpos 扫描（全球库约 21.4 万次），不复制字符串区。
     */
    private function buildOffsets()
    {
        $d = $this->data;
        $len = $this->dataLen;
        $pos = $this->stringBase;
        $start = $pos;

        $buf = '';
        $chunk = array();
        while (($pos = strpos($d, "\t", $pos)) !== false) {
            $chunk[] = $start;
            $chunk[] = $pos;
            if (count($chunk) >= 8192) {
                /* PHP 5.4 无 `...` 展开，用 call_user_func_array 等价实现 */
                $buf .= call_user_func_array('pack', array_merge(array('V*'), $chunk));
                $chunk = array();
            }
            $pos++;
            $start = $pos;
        }
        // 末串（文件以 '\t' 结尾时为空串，end 同样为文件长度，与旧版一致）
        $chunk[] = $start;
        $chunk[] = $len;
        $buf .= call_user_func_array('pack', array_merge(array('V*'), $chunk));

        $this->offsets = $buf;
    }

    /**
     * 读取 `<db>.qidx` 附带索引。成功返回 true 并填充 offsets/stringCount。
     *
     * 文件格式（16 字节头 + 偏移数据）：
     *   0..3   'QZI1'
     *   4..7   stringCount  (u32 LE)
     *   8..11  dataLen      (u32 LE)   —— 与 db 文件长度比对，防错配
     *   12..15 nodeCount    (u32 LE)   —— 二次校验
     *   16..   偏移数据 stringCount * 8 字节
     */
    protected function loadQidx($dbPath)
    {
        $idx = $dbPath . '.qidx';
        if (!is_file($idx)) {
            return false;
        }
        $fp = @fopen($idx, 'rb');
        if (!$fp) {
            return false;
        }
        $head = fread($fp, 16);
        if (strlen($head) !== 16 || substr($head, 0, 4) !== self::QIDX_MAGIC) {
            fclose($fp);
            return false;
        }
        $h = unpack('V3', substr($head, 4, 12));
        $stringCount = $h[1];
        if ($h[2] !== $this->dataLen || $h[3] !== $this->nodeCount || $stringCount <= 0) {
            fclose($fp);
            return false;
        }
        $need = $stringCount * 8;
        $buf = stream_get_contents($fp, $need);
        fclose($fp);
        if ($buf === false || strlen($buf) !== $need) {
            return false;
        }
        // 末项 end 必须等于文件长度，否则视为损坏
        $last = unpack('V2', substr($buf, $need - 8, 8));
        if ($last[2] !== $this->dataLen || $last[1] >= $this->dataLen) {
            return false;
        }
        $this->offsets = $buf;
        $this->stringCount = $stringCount;
        return true;
    }

    /** 节点区全部跳转合法性（O(节点数)，仅 strict / 离线校验时执行）。 */
    private function validateNodes()
    {
        $d = $this->data;
        $nodeCount = $this->nodeCount;
        $stringCount = $this->stringCount;
        $childCount = $nodeCount * 2;
        $chunkChildren = 65536;
        $base = $this->nodeBase;
        for ($c = 0; $c < $childCount; $c += $chunkChildren) {
            $n = min($chunkChildren, $childCount - $c);
            $u = unpack('C*', substr($d, $base + $c * 3, $n * 3));
            $end = $n * 3;
            for ($j = 1; $j <= $end; $j += 3) {
                $v = ($u[$j] << 16) | ($u[$j + 1] << 8) | $u[$j + 2];
                if (($v & self::END_MASK) !== 0) {
                    if (($v & self::COMPL_MASK) >= $stringCount) {
                        throw new \RuntimeException('Bad node jump');
                    }
                } elseif ($v >= $nodeCount) {
                    throw new \RuntimeException('Bad node jump');
                }
            }
            unset($u);
        }
    }

    /**
     * 常驻内存 ≈ 文件大小 + 偏移表，加载前按需提升 memory_limit。
     * 老主机常见 memory_limit = 128M，本版峰值约 37MB，通常无需调整。
     */
    private static function ensureMemory($dataLen)
    {
        $limit = ini_get('memory_limit');
        if ($limit === false || $limit === '-1' || $limit === '') {
            return;
        }
        $val = (int) $limit;
        $mult = 1;
        $last = strtolower(substr($limit, -1));
        if ($last === 'g') {
            $mult = 1073741824;
        } elseif ($last === 'm') {
            $mult = 1048576;
        } elseif ($last === 'k') {
            $mult = 1024;
        }
        $need = $dataLen * 2 + 33554432; /* 2 倍文件 + 32MB 余量 */
        if ($val * $mult < $need) {
            @ini_set('memory_limit', (string) (int) ceil($need / 1048576) . 'M');
        }
    }

    /** 查询 IP 字符串, 未命中/非法返回 ''。 */
    public function find($ip)
    {
        $prefix = 0;
        $suffix = 0;
        if (!self::parseIp($ip, $prefix, $suffix)) {
            return '';
        }
        return $this->findParts($prefix, $suffix);
    }

    /**
     * 直接取单个字段（0-based），避免 explode('|', ...) 分配数组。
     */
    public function findField($ip, $index)
    {
        if (!is_int($index)) {
            $index = (int) $index;
        }
        if ($index < 0) {
            return '';
        }
        $s = $this->find($ip);
        if ($s === '') {
            return '';
        }
        $start = 0;
        for ($i = 0; $i < $index; $i++) {
            $pos = strpos($s, '|', $start);
            if ($pos === false) {
                return '';
            }
            $start = $pos + 1;
        }
        $end = strpos($s, '|', $start);
        if ($end === false) {
            $res = substr($s, $start);
            return $res === false ? '' : $res;
        }
        if ($end <= $start) {
            return '';
        }
        return substr($s, $start, $end - $start);
    }

    /**
     * 整数查询（uint32 语义）。
     * 32 位 PHP 上传入的负数同样正确（掩码取高低 16 位）。
     */
    public function findUint($ipInt)
    {
        if (!is_int($ipInt)) {
            $ipInt = (int) $ipInt;
        }
        return $this->findParts(($ipInt >> 16) & 0xFFFF, $ipInt & 0xFFFF);
    }

    /** 内部查询入口：直接吃前 16 位 / 后 16 位，避免 32 位平台的 uint32 表示问题。 */
    protected function findParts($prefix, $suffix)
    {
        $record = $this->first[$prefix];
        $d = $this->data;
        $base = $this->nodeBase;
        $limit = $this->stringBase;
        $hops = 0;
        // 后缀 16 位 -> 最多 16 跳; 超限说明文件非法 (fail-closed)
        while (($record & self::END_MASK) === 0) {
            if ($hops >= 16) {
                return '';
            }
            $hops++;
            $o = $base + $record * 6 + (($suffix >> 15) & 1) * 3;
            if ($o + 2 >= $limit) {
                return '';
            }
            $record = (ord($d[$o]) << 16) | (ord($d[$o + 1]) << 8) | ord($d[$o + 2]);
            $suffix = ($suffix << 1) & 0xFFFF;
        }
        $index = $record & self::COMPL_MASK;
        if ($index >= $this->stringCount) {
            return '';
        }
        $pair = unpack('V2', substr($this->offsets, $index * 8, 8));
        // 越界防护：坏/篡改的 .qidx 可能给出 file 外的偏移（mmap 下会直接越界读）。
        // 用已缓存的 $limit 与 $this->dataLen 比较，避免多读一次属性。
        if ($pair[2] <= $pair[1] || $pair[1] < $limit || $pair[2] > $this->dataLen) {
            return '';
        }
        return substr($d, $pair[1], $pair[2] - $pair[1]);
    }

    public function nodeCount()
    {
        return $this->nodeCount;
    }

    public function stringCount()
    {
        return $this->stringCount;
    }

    /**
     * 离线全量校验（CLI / 部署后自检用）。合法返回 true，非法抛 RuntimeException。
     */
    public static function verify($dbPath)
    {
        $bytes = @file_get_contents($dbPath);
        if ($bytes === false) {
            throw new \RuntimeException('Failed to read database file: ' . $dbPath);
        }
        $db = self::fromBytes($bytes, true);
        return $db->nodeCount() > 0;
    }

    /**
     * 生成 `<db>.qidx` 附带索引（部署/打包时跑一次）。
     *
     * 作用：把"扫 21 万次 strpos 建偏移表"这一步的结果固化到文件里，
     * 让每个请求的加载从 ~15ms 降到 ~5ms。老机器上收益更明显。
     *
     * 用法：php build_qidx.php <db 路径>
     *
     * @param string $dbPath
     * @return string 生成的索引文件路径
     */
    public static function buildIndex($dbPath)
    {
        $data = @file_get_contents($dbPath);
        if ($data === false) {
            throw new \RuntimeException('Failed to read database file: ' . $dbPath);
        }
        $ref = new \ReflectionClass('Qqzeng\\Ip\\IpDbSearch');
        $obj = $ref->newInstanceWithoutConstructor();
        // 传 null 路径 = 不读 .qidx，强制现场构建，保证写出的索引是"从 db 算出来的"
        $obj->load($data, null, false);

        $payload = self::QIDX_MAGIC
            . pack('V3', $obj->stringCount, $obj->dataLen, $obj->nodeCount)
            . $obj->offsets;

        $idx = $dbPath . '.qidx';
        $tmp = $idx . '.tmp';
        if (@file_put_contents($tmp, $payload) === false) {
            throw new \RuntimeException('Cannot write index file: ' . $tmp);
        }
        if (!@rename($tmp, $idx)) {
            @unlink($tmp);
            throw new \RuntimeException('Cannot replace index file: ' . $idx);
        }
        return $idx;
    }

    /**
     * 严格 IPv4 解析：每段 1~3 位数字且 <=255，恰好 4 段。
     * 成功返回 true 并写出 prefix(前 16 位) / suffix(后 16 位)。
     *
     * 手写而非 filter_var / ip2long：
     *   1. 老主机常常裁剪 filter / ctype 扩展；
     *   2. ip2long 在 32 位 PHP 上返回负数，无法与"非法"区分；
     *   3. 逐字符比较用 ord()，避开 PHP 5/7 把单字符字符串当数字比较的坑
     *      （'a' >= '0' 在 PHP 7 里为 true）。
     * 语义与 Go/Java/C#/Rust 的逐字符实现完全一致（每段 <= 3 位）。
     */
    private static function parseIp($ip, &$prefix, &$suffix)
    {
        if (!is_string($ip)) {
            return false;
        }
        $len = strlen($ip);
        if ($len < 7 || $len > 15) {
            return false;
        }
        $p0 = 0;
        $p1 = 0;
        $p2 = 0;
        $pi = 0;
        $val = 0;
        $digits = 0;
        for ($i = 0; $i < $len; $i++) {
            $c = ord($ip[$i]);
            if ($c >= 48 && $c <= 57) {
                $val = $val * 10 + ($c - 48);
                if ($val > 255) {
                    return false;
                }
                if (++$digits > 3) {
                    return false;
                }
            } elseif ($c === 46) { /* '.' */
                if ($digits === 0 || $pi >= 3) {
                    return false;
                }
                if ($pi === 0) {
                    $p0 = $val;
                } elseif ($pi === 1) {
                    $p1 = $val;
                } else {
                    $p2 = $val;
                }
                $pi++;
                $val = 0;
                $digits = 0;
            } else {
                return false;
            }
        }
        if ($digits === 0 || $pi !== 3) {
            return false;
        }
        $prefix = ($p0 << 8) | $p1;
        $suffix = ($p2 << 8) | $val;
        return true;
    }

    /**
     * 兼容旧 API：返回 uint32 整数，非法返回 -1。
     * 注意：32 位 PHP 上 >= 128.0.0.0 的结果为负数，这是 uint32 在 32 位平台的
     * 固有表示；`find()` 不依赖本方法的符号位，请勿用 `$v < 0` 判断合法性。
     */
    public static function fastParseIp($ip)
    {
        $prefix = 0;
        $suffix = 0;
        if (!self::parseIp($ip, $prefix, $suffix)) {
            return -1;
        }
        return ($prefix << 16) | $suffix;
    }
}
