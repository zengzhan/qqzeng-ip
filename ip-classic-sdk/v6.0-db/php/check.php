<?php

/**
 * qqzeng-ip 6.0 PHP 环境自检
 *
 * 用法:
 *   php check.php [db 路径]
 *   php check.php                    # 自动探测
 *
 * 输出: 环境能力 → 选路结果 → 实测加载/内存/查询 → 结论与建议
 *
 * 用途: 客户报"慢"的时候，让他跑这个，一条命令定位是磁盘慢、CPU 慢、
 *       内存不足，还是根本没放 .qidx。
 */

if (PHP_SAPI !== 'cli') {
    header('Content-Type: text/plain; charset=utf-8');
}

require_once dirname(__FILE__) . '/src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

function qz_line($k, $v)
{
    printf("%-10s: %s\n", $k, $v);
}

echo "================ qqzeng-ip 6.0 PHP 自检 ================\n";

/* ---------- 1. 环境 ---------- */
qz_line('PHP', PHP_VERSION . ' (' . (PHP_INT_SIZE === 8 ? '64-bit' : '32-bit') . ', ' . PHP_SAPI . ')');
qz_line('内存上限', ini_get('memory_limit') === false ? '(unknown)' : ini_get('memory_limit'));
qz_line('FFI 扩展', extension_loaded('ffi') ? '已安装' : '未安装');
qz_line('ffi.enable', (string) ini_get('ffi.enable') . (ini_get('ffi.enable') === 'preload' ? '（preload 下脚本不可用）' : ''));
qz_line('OPcache', function_exists('opcache_get_status') && @opcache_get_status(false) ? '已启用' : '未启用');

/* ---------- 2. 数据库 ---------- */
$dbPath = isset($argv[1]) ? $argv[1] : null;
if ($dbPath === null) {
    $dbPath = IpDbSearch::findDbPath();
}
if ($dbPath === null || !is_file($dbPath)) {
    echo "\n[失败] 找不到数据库文件。请显式传入路径：php check.php /path/to/qqzeng-ip-6.0-global.db\n";
    exit(1);
}
$sizeMb = filesize($dbPath) / 1048576;
qz_line('数据库', $dbPath);
qz_line('文件大小', sprintf('%.1f MB', $sizeMb));

$qidx = $dbPath . '.qidx';
$hasQidx = is_file($qidx);
qz_line('附带索引', $hasQidx ? sprintf('有（%.1f MB）', filesize($qidx) / 1048576) : '无');

/* ---------- 3. 选路 ---------- */
echo "\n---------------- 选路 ----------------\n";
$willMmap = IpDbSearch::mmapAvailable() && $hasQidx;
qz_line('mmap 能力', IpDbSearch::mmapAvailable() ? '可用' : '不可用');
qz_line('预计走', $willMmap ? 'mmap 零拷贝模式' : ($hasQidx ? '缓冲模式 + 附带索引' : '缓冲模式（现场建索引）'));

/* ---------- 4. 实测 ---------- */
echo "\n---------------- 实测 ----------------\n";
$t0 = microtime(true);
try {
    $db = IpDbSearch::fromPath($dbPath);
} catch (Exception $e) {
    echo "[失败] 加载异常: " . $e->getMessage() . "\n";
    exit(1);
}
$loadMs = (microtime(true) - $t0) * 1000;

$actual = get_class($db);
qz_line('实际实现', $actual);
qz_line('加载耗时', sprintf('%.1f ms', $loadMs));
qz_line('峰值内存', sprintf('%.1f MB', memory_get_peak_usage(true) / 1048576));

// 正确性抽查
$sample = $db->find('58.213.198.68');
qz_line('抽查结果', $sample === '' ? '（空，可能不是全球库）' : $sample);

// 查询吞吐
$n = 200000;
$seed = 123456789;
$t0 = microtime(true);
$ck = 0;
for ($i = 0; $i < $n; $i++) {
    $seed = $seed * 48271 % 2147483647;
    $ck += strlen($db->findUint($seed));
}
$qms = (microtime(true) - $t0) * 1000;
qz_line('查询吞吐', sprintf('%d 次 / %.1f ms = %.2f M QPS（checksum %d）', $n, $qms, $n / $qms / 1000, $ck));

/* ---------- 5. 结论 ---------- */
echo "\n---------------- 结论 ----------------\n";
if ($loadMs < 10) {
    echo "加载耗时正常，无需调整。\n";
} elseif ($loadMs < 50) {
    echo "加载耗时偏高但不影响使用。若要更快：\n";
    if (!$hasQidx) {
        echo "  * 生成附带索引: php build_qidx.php " . escapeshellarg($dbPath) . "  （可省约 10 ms）\n";
    }
    if (!$willMmap && PHP_VERSION_ID >= 70400) {
        echo "  * 打开 FFI（php.ini 里 ffi.enable=1 后重启）可降到约 3 ms\n";
    }
} elseif ($loadMs < 300) {
    echo "加载明显偏慢，建议排查：\n";
    if (!$hasQidx) {
        echo "  * 先补 .qidx: php build_qidx.php " . escapeshellarg($dbPath) . "\n";
    }
    echo "  * 确认 db 是否在网络盘 / 机械盘（把 db 放本地 SSD 或 tmpfs）\n";
    echo "  * 确认 PHP-FPM 是否被 CPU 限速（php-fpm.conf 的 cpu 配额 / 容器 limit）\n";
} else {
    echo "加载严重偏慢（旧版每请求就是这个量级，也是客户报 20 秒的根源）。\n";
    echo "  * 先确认没有在循环里反复调用 fromPath()\n";
    echo "  * 再确认 db 不在网络存储上\n";
    echo "  * 详细排查见 docs/PHP_PERF_EVALUATION.md 附录\n";
}

$peak = memory_get_peak_usage(true) / 1048576;
$limit = ini_get('memory_limit');
if ($limit !== false && $limit !== '-1') {
    $m = (int) $limit;
    $u = strtolower(substr($limit, -1));
    if ($u === 'g') {
        $m *= 1024;
    } elseif ($u === 'k') {
        $m /= 1024;
    }
    if ($m > 0 && $peak > $m * 0.8) {
        echo "注意: 峰值内存已接近 memory_limit，建议调到 64M 以上。\n";
    }
}

echo "\n完成。\n";
