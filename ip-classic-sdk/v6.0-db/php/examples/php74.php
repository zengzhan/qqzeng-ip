<?php

/**
 * 示例：PHP 7.4 ~ 8.x（自动启用 mmap 零拷贝）
 *
 * 运行: php examples/php74.php [db路径]
 *
 * 这个版本区间是"什么都不用改"——同一份 src/IpDbSearch.php，
 * SDK 会自己判断能不能开 mmap：
 *
 *   PHP >= 7.4  +  ffi 扩展已装  +  ffi.enable = 1  +  有 .qidx
 *      => IpDbSearchMmap（加载 3 ms，常驻 6 MB，完全不读那 33 MB）
 *   否则
 *      => IpDbSearch（加载 6 ms，常驻 37 MB）
 *
 * 想开 mmap：php.ini 里把 ffi.enable 从默认的 preload 改成 1，重启 PHP-FPM。
 * 注意 ffi.enable=1 允许任意 PHP 代码调 C 函数，有安全合规要求的场景可以保持关闭。
 */

require dirname(__FILE__) . '/../src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

$dbPath = $argv[1] ?? IpDbSearch::findDbPath();
if ($dbPath === null) {
    exit("找不到数据库，请显式传入路径: php examples/php74.php /path/to/qqzeng-ip-6.0-global.db\n");
}

/* ---- 1. 让 SDK 自己选路 ---- */
$t0 = microtime(true);
$db = IpDbSearch::fromPath($dbPath);
$loadMs = (microtime(true) - $t0) * 1000;

printf("PHP %s / ffi.enable=%s\n", PHP_VERSION, ini_get('ffi.enable') ?: '(未设置)');
printf("mmap 可用 : %s\n", IpDbSearch::mmapAvailable() ? '是' : '否');
printf("实现类    : %s\n", get_class($db));
printf("加载耗时  : %.1f ms\n", $loadMs);
printf("峰值内存  : %.1f MB\n\n", memory_get_peak_usage(true) / 1048576);

echo $db->find('58.213.198.68'), "\n\n";

/* ---- 2. 如果你确定不要 mmap（比如要排障）---- */
// IpDbSearch::disableMmap();
// $db = IpDbSearch::fromPath($dbPath);   // 现在会走缓冲模式

/* ---- 3. 强制指定某个实现（一般不需要）---- */
// 走缓冲模式（即使 FFI 可用）：
//   $buf = IpDbSearch::fromPath($dbPath, true);   // $strict=true 也会绕过 mmap
// 强制要 mmap（条件不满足直接抛异常，适合压测/运维确认）：
//   $mm = IpDbSearch::fromPathMmap($dbPath);
//   var_dump($mm->isMmap());   // true

/* ---- 4. 吞吐对比 ---- */
$n = 200000;
$seed = 123456789;
$t0 = microtime(true);
$ck = 0;
for ($i = 0; $i < $n; $i++) {
    $seed = $seed * 48271 % 2147483647;
    $ck += strlen($db->findUint($seed));
}
$ms = (microtime(true) - $t0) * 1000;
printf("%d 次整数查询: %.1f ms (%.2f M QPS)\n", $n, $ms, $n / $ms / 1000);
