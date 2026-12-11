<?php

/**
 * 示例：PHP 5.4 ~ 5.6（老虚拟主机 / 老 CMS）
 *
 * 运行: php examples/php54.php [db路径]
 *
 * 这个版本上能做什么、不能做什么：
 *   ✅ 字符串查询、整数查询、批量查询，全部可用
 *   ✅ 不需要任何扩展（filter / ctype 都不用）
 *   ✅ 32 位 PHP 也能跑
 *   ❌ 用不了 mmap 零拷贝（FFI 是 PHP 7.4 才有的）
 *
 * 预期：全球库加载约 15 ms（有 .qidx 时约 6 ms），常驻约 37 MB。
 *
 * 注意：本文件刻意不使用任何 PHP 7 语法，确保在 5.4 上能直接 parse。
 */

require dirname(__FILE__) . '/../src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

// ---- 1. 指定路径（推荐：避免自动探测的不确定性）----
$dbPath = isset($argv[1]) ? $argv[1] : IpDbSearch::findDbPath();
if ($dbPath === null) {
    exit("找不到数据库，请显式传入路径: php examples/php54.php /path/to/qqzeng-ip-6.0-global.db\n");
}

$t0 = microtime(true);
$db = IpDbSearch::fromPath($dbPath);
printf("加载耗时 %.1f ms，峰值内存 %.1f MB\n\n", (microtime(true) - $t0) * 1000, memory_get_peak_usage(true) / 1048576);

// ---- 2. 单条查询 ----
$ip = '58.213.198.68';
echo $ip, ' -> ', $db->find($ip), "\n";

// ---- 3. 拆字段（返回 11 段，用 | 分隔）----
$parts = explode('|', $db->find($ip));
$fields = array('大洲', '国家', '省', '市', '区县', '运营商', '区划码', '国家英文', 'ISO', '经度', '纬度');
foreach ($fields as $i => $name) {
    if (isset($parts[$i]) && $parts[$i] !== '') {
        echo '  ', $name, ': ', $parts[$i], "\n";
    }
}

// ---- 4. 非法输入不会抛异常，返回空串 ----
echo "\n非法输入: ";
var_dump($db->find('1..2.3'), $db->find('256.1.1.1'), $db->find(''));

// ---- 5. 整数入口（批量时比字符串入口快约 30%）----
// 注意 32 位 PHP 上 >= 128.0.0.0 的 uint32 是负数，findUint 照样正确
echo "\nfindUint(0x08080808) -> ", $db->findUint(0x08080808), "\n";

// ---- 6. 同一请求内复用：不要再 fromPath 第二次 ----
$db2 = IpDbSearch::fromPath($dbPath);
echo "\n实例复用: ", ($db === $db2 ? 'yes（不会重复加载）' : 'no'), "\n";
