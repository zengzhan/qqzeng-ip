<?php

/**
 * qqzeng-ip 6.0 (.db) PHP 版冒烟测试。
 *
 * 覆盖：加载耗时/内存、字符串入口与整数入口一致性、非法 IP 拒绝、
 *       同路径实例复用、fromBytes 独立实例、32 位平台负数 uint32 语义、
 *       .qidx 附带索引（有则用、无则现场构建）。
 */

require_once dirname(__FILE__) . '/src/IpDbSearch.php';
require_once dirname(__FILE__) . '/src/IpDbSearchOptimized.php';

/* 同时持有两个实例做对比, 预先抬高内存上限 */
if ((string) ini_get('memory_limit') !== '-1') {
    ini_set('memory_limit', '1024M');
}

use Qqzeng\Ip\IpDbSearch;
use Qqzeng\Ip\IpDbSearchOptimized;

function main()
{
    $path = IpDbSearch::findDbPath();
    if ($path === null) {
        echo "数据库未找到, 跳过\n";
        return;
    }

    $t0 = microtime(true);
    $db = IpDbSearch::fromPath($path);
    $loadMs = (microtime(true) - $t0) * 1000;
    printf(
        "数据库加载完成: %s, nodes=%d, strings=%d, 耗时 %.1f ms, 峰值内存 %.1f MB, qidx=%s\n",
        get_class($db),
        $db->nodeCount(),
        $db->stringCount(),
        $loadMs,
        memory_get_peak_usage(true) / 1048576,
        is_file($path . '.qidx') ? 'yes' : 'no'
    );

    foreach (array('1.10.11.12', '8.8.8.8', '58.213.198.68', '255.255.255.255', '1..2.3') as $ip) {
        echo $ip, ' -> ', $db->find($ip), "\n";
    }

    // 字符串入口 == 整数入口
    assert($db->findUint(0x01020304) === $db->find('1.2.3.4'));
    assert($db->findUint(0xFFFFFFFF) === $db->find('255.255.255.255'));
    assert($db->findUint(0) === $db->find('0.0.0.0'));

    // 32 位平台：>= 128.0.0.0 的 uint32 会以负数表示，findUint 必须照样正确
    assert($db->findUint(-1062731776) === $db->find('192.168.1.0'));

    // 非法输入一律返回空串
    $bad = array('1..2.3', '1.2.3', '1.2.3.4.5', '256.1.1.1', '0008.8.8.8',
                 ' 1.2.3.4', '1.2.3.4 ', '.1.2.3', '1.2.3.', '::1', 'abc', '', null, 123);
    foreach ($bad as $ip) {
        assert($db->find($ip) === '');
    }

    // 严格解析器本身
    assert(IpDbSearch::fastParseIp('1.2.3.4') === 0x01020304);
    assert(IpDbSearch::fastParseIp('1..2.3') === -1);
    assert(IpDbSearch::fastParseIp('01.2.3.4') === 0x01020304);

    // 同路径实例复用: 不得重复读盘/解析
    assert(IpDbSearch::fromPath($path) === $db);
    $t1 = microtime(true);
    for ($i = 0; $i < 1000; $i++) {
        IpDbSearch::fromPath($path);
    }
    printf("同路径复用 1000 次: %.3f ms\n", (microtime(true) - $t1) * 1000);

    // fromBytes 独立实例（且不读 .qidx，走现场构建）
    $db2 = IpDbSearch::fromBytes((string) file_get_contents($path));
    assert($db2 !== $db);
    assert($db2->find('8.8.8.8') === $db->find('8.8.8.8'));

    // 弃用别名转发
    assert(IpDbSearchOptimized::getInstance() instanceof IpDbSearch);

    // 统一入口 qzdb.php：findField 零数组分配与 explode 一致 + qzdb_reset 清空缓存实例
    require_once dirname(__FILE__) . '/qzdb.php';
    qzdb_reset();
    assert(qzdb_register($path) === true);
    $full = qzdb('58.213.198.68');
    $parts = explode('|', $full);
    for ($fi = 0; $fi < 12; $fi++) {
        $expected = isset($parts[$fi]) ? $parts[$fi] : '';
        assert(qzdb_field('58.213.198.68', $fi) === $expected);
    }
    assert(qzdb_field('58.213.198.68', -1) === '');
    assert(qzdb_field('1..2.3', 3) === '');
    qzdb_reset();
    assert(qzdb_register($path) === true);
    assert(qzdb('8.8.8.8') === $db->find('8.8.8.8'));

    // 末空串（文件以 '\t' 结尾）与边界保护：必须返回 '' 而非 false
    $hdr = pack('V', 1);
    $first = str_repeat(pack('CCC', 0x80, 0x00, 0x01), 65536); // string index 1 -> 末空串
    $nodes = str_repeat("\0", 6);
    $synthetic = $hdr . $first . $nodes . "hit\t";
    $synDb = IpDbSearch::fromBytes($synthetic);
    assert($synDb->find('1.2.3.4') === '');

    echo "ok\n";
}

main();

