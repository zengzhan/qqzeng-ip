<?php

/**
 * 生成 `<db>.qidx` 附带索引。
 *
 * 用法:
 *   php build_qidx.php <db 路径> [<db 路径> ...]
 *   php build_qidx.php                      # 自动探测默认数据库
 *
 * 作用: 把"扫 21 万次 strpos 建字符串偏移表"的结果固化到文件, 让 PHP 每个请求
 *       的加载从 ~15ms 降到 ~5ms。部署/打包时跑一次即可, 运行期不需要写权限。
 *
 * 安全: 索引头里带 db 的文件长度与 nodeCount, 与 db 不匹配时 SDK 自动忽略并
 *       回退到现场构建, 不会返回错值。db 更新后请重新跑本脚本。
 */

if (PHP_SAPI !== 'cli') {
    exit("cli only\n");
}

require_once dirname(__FILE__) . '/src/IpDbSearch.php';

$args = array_slice($argv, 1);
if (count($args) === 0) {
    $auto = Qqzeng\Ip\IpDbSearch::findDbPath();
    if ($auto === null) {
        fwrite(STDERR, "usage: php build_qidx.php <db path> [...]\n");
        exit(2);
    }
    $args = array($auto);
}

$failed = 0;
foreach ($args as $db) {
    if (!is_file($db)) {
        fwrite(STDERR, "skip (not a file): $db\n");
        $failed++;
        continue;
    }
    $t0 = microtime(true);
    try {
        $idx = Qqzeng\Ip\IpDbSearch::buildIndex($db);
    } catch (Exception $e) {
        fwrite(STDERR, "FAIL $db: " . $e->getMessage() . "\n");
        $failed++;
        continue;
    }
    printf(
        "%s\n  -> %s  (%.1f KB, %.0f ms)\n",
        $db,
        $idx,
        filesize($idx) / 1024,
        (microtime(true) - $t0) * 1000
    );
}

exit($failed === 0 ? 0 : 1);
