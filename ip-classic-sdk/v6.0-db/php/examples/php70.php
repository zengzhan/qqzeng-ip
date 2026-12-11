<?php

/**
 * 示例：PHP 7.0 ~ 7.3
 *
 * 运行: php examples/php70.php [db路径]
 *
 * 这三个版本和 5.4 一样走缓冲模式 —— 它们没有 FFI，做不了零拷贝。
 *
 * 如果你在 7.0~7.3 上仍然嫌加载慢，按性价比排序：
 *   1. 放上 .qidx（加载 15 ms → 6 ms，零代码改动）
 *   2. 升级到 7.4+（白拿 mmap：6 ms → 3 ms，内存 37 MB → 6 MB）
 *   3. db 放本地 SSD / tmpfs，别放网络盘
 *   4. 上常驻运行时（Swoole / FrankenPHP），彻底消灭每请求加载
 *
 * 本文件可以用 7.x 语法（`??`、标量类型等），但为了对比只保留了最朴素的写法。
 */

require dirname(__FILE__) . '/../src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

$dbPath = isset($argv[1]) ? $argv[1] : IpDbSearch::findDbPath();
if ($dbPath === null) {
    exit("找不到数据库，请显式传入路径: php examples/php70.php /path/to/qqzeng-ip-6.0-global.db\n");
}

$t0 = microtime(true);
$db = IpDbSearch::fromPath($dbPath);
$loadMs = (microtime(true) - $t0) * 1000;

printf("PHP %s\n", PHP_VERSION);
printf("实现类   : %s\n", get_class($db));
printf("加载耗时 : %.1f ms\n", $loadMs);
printf("峰值内存 : %.1f MB\n", memory_get_peak_usage(true) / 1048576);
printf("附带索引 : %s\n\n", is_file($dbPath . '.qidx') ? '有' : '无（可跑 build_qidx.php 生成）');

echo $db->find('8.8.8.8'), "\n\n";

// 批量：用整数入口
$ips = array('1.1.1.1', '8.8.8.8', '114.114.114.114', '223.5.5.5', '58.213.198.68');
foreach ($ips as $ip) {
    printf("%-16s %s\n", $ip, $db->find($ip));
}

// 吞吐自测
$n = 200000;
$seed = 123456789;
$t0 = microtime(true);
$ck = 0;
for ($i = 0; $i < $n; $i++) {
    $seed = $seed * 48271 % 2147483647;
    $ck += strlen($db->findUint($seed));
}
$ms = (microtime(true) - $t0) * 1000;
printf("\n%d 次整数查询: %.1f ms (%.2f M QPS)\n", $n, $ms, $n / $ms / 1000);
