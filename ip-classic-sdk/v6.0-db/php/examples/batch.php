<?php

/**
 * 示例：批量查询（离线跑批 / CSV 导入 / 日志补全）
 *
 * 运行:
 *   php examples/batch.php ips.txt [db路径]
 *   cat ips.txt | php examples/batch.php - [db路径]
 *
 * 输出: 每行 "ip<TAB>结果"
 *
 * 批量场景的两个关键点：
 *   1. **加载一次，查到底**。不要在循环里 fromPath。
 *   2. 能用整数入口就用整数入口（省掉每行一次的 IP 字符串解析）。
 */

require dirname(__FILE__) . '/../src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

$input  = isset($argv[1]) ? $argv[1] : '-';
$dbPath = isset($argv[2]) ? $argv[2] : IpDbSearch::findDbPath();

if ($dbPath === null) {
    fwrite(STDERR, "找不到数据库，请显式传入: php examples/batch.php ips.txt /path/to/qqzeng-ip-6.0-global.db\n");
    exit(2);
}

$t0 = microtime(true);
$db = IpDbSearch::fromPath($dbPath);
fprintf(STDERR, "loaded %s in %.1f ms, peak %.1f MB\n", get_class($db), (microtime(true) - $t0) * 1000, memory_get_peak_usage(true) / 1048576);

$fp = ($input === '-') ? STDIN : @fopen($input, 'rb');
if (!$fp) {
    fwrite(STDERR, "打不开输入: $input\n");
    exit(2);
}

$n = 0;
$hit = 0;
$t0 = microtime(true);

while (($line = fgets($fp)) !== false) {
    $ip = trim($line);
    if ($ip === '' || $ip[0] === '#') {
        continue;
    }
    $geo = $db->find($ip);
    if ($geo !== '') {
        $hit++;
    }
    echo $ip, "\t", $geo, "\n";
    $n++;
}

if ($input !== '-') {
    fclose($fp);
}

$ms = (microtime(true) - $t0) * 1000;
fprintf(
    STDERR,
    "\n%d 行 / %.1f ms = %.0f 行/秒（命中 %d，未命中 %d）\n",
    $n,
    $ms,
    $ms > 0 ? $n / ($ms / 1000) : 0,
    $hit,
    $n - $hit
);
