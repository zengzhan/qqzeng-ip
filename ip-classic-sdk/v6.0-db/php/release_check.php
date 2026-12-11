<?php

/**
 * qqzeng-ip 6.0 PHP —— 发版/交付自检（一键闭环）
 *
 * 用法:
 *   php release_check.php [db路径]                  # 全量自检，输出 PASS/FAIL
 *   php release_check.php [db路径] --write-golden   # 生成 <db>.golden.php 基准文件
 *
 * 设计目标：**在客户的任意宿主机上都能跑**，所以本文件同样只用 PHP 5.4 语法。
 * 在 PHP 5.6 / 7.4 / 8.x 上各跑一次，输出全 PASS 即视为该版本闭环。
 *
 * 检查项（不需要网络、不需要写盘、不需要额外扩展）:
 *   1. 环境画像（版本/位数/memory_limit/扩展/qidx）
 *   2. 加载耗时与峰值内存
 *   3. 自洽性：find(字符串) 与 findUint(整数) 必须逐条一致（2 万随机 IP）
 *   4. 非法输入必须返回 ''（14 种）
 *   5. 极端 IP 不得崩溃（0.0.0.0 / 127.0.0.1 / 255.255.255.255）
 *   6. findField 与 explode('|') 逐槽位一致（500 IP × 11 字段，含空字段）
 *   7. 合成坏库：环形节点 / 越界叶子 / 截断 / 坏头 —— 必须 fail-closed 不崩
 *   8. 实例池：同路径必须返回同一实例
 *   9. 泄漏：200 轮"建池→清池"后内存不得线性增长
 *  10. 基准向量（若存在 <db>.golden.php）：逐条比对结果
 *
 * 退出码: 0 = 全通过；1 = 有 FAIL；2 = 无法运行（找不到 db 等）
 */

if (PHP_SAPI !== 'cli') {
    header('Content-Type: text/plain; charset=utf-8');
}

require_once dirname(__FILE__) . '/src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

/* ---------------------------------------------------------------- 输出工具 */

$GLOBALS['__fail'] = 0;
$GLOBALS['__pass'] = 0;
$GLOBALS['__skip'] = 0;

function rp($ok, $name, $detail = '')
{
    if ($ok === null) {
        $GLOBALS['__skip']++;
        printf("[SKIP] %-34s %s\n", $name, $detail);
        return;
    }
    if ($ok) {
        $GLOBALS['__pass']++;
        printf("[PASS] %-34s %s\n", $name, $detail);
    } else {
        $GLOBALS['__fail']++;
        printf("[FAIL] %-34s %s\n", $name, $detail);
    }
}

function kv($k, $v)
{
    printf("       %-14s %s\n", $k, $v);
}

function ip4($v)
{
    return (($v >> 24) & 255) . '.' . (($v >> 16) & 255) . '.' . (($v >> 8) & 255) . '.' . ($v & 255);
}

function mem_mb($bytes)
{
    return round($bytes / 1048576, 1);
}

/* ---------------------------------------------------------------- 参数 */

$args = PHP_SAPI === 'cli' ? array_slice($argv, 1) : array();
$writeGolden = false;
$dbPath = null;
foreach ($args as $a) {
    if ($a === '--write-golden') {
        $writeGolden = true;
    } elseif ($dbPath === null) {
        $dbPath = $a;
    }
}
if ($dbPath === null) {
    $dbPath = IpDbSearch::findDbPath();
}
if ($dbPath === null || !is_file($dbPath)) {
    fwrite(STDERR, "找不到数据库。用法: php release_check.php /path/to/qqzeng-ip-6.0-global.db\n");
    exit(2);
}

echo "================ qqzeng-ip 6.0 PHP 发版自检 ================\n\n";

/* ---------------------------------------------------------------- 1. 环境 */

echo "-- 1. 环境 --\n";
kv('PHP', PHP_VERSION . ' (' . (PHP_INT_SIZE === 8 ? '64-bit' : '32-bit') . ', ' . PHP_SAPI . ')');
kv('memory_limit', (string) ini_get('memory_limit'));
kv('ffi', extension_loaded('ffi') ? 'yes / ffi.enable=' . (string) ini_get('ffi.enable') : 'no');
kv('db', $dbPath);
kv('db 大小', mem_mb(filesize($dbPath)) . ' MB');
$qidxPath = $dbPath . '.qidx';
kv('.qidx', is_file($qidxPath) ? mem_mb(filesize($qidxPath)) . ' MB' : '缺失');
kv('mmap 能力', IpDbSearch::mmapAvailable() ? '可用' : '不可用');

/* ---------------------------------------------------------------- 2. 加载 */

echo "\n-- 2. 加载 --\n";
$t0 = microtime(true);
try {
    $db = IpDbSearch::fromPath($dbPath);
} catch (Exception $e) {
    rp(false, '加载数据库', $e->getMessage());
    echo "\n结果: 无法继续\n";
    exit(1);
}
$loadMs = (microtime(true) - $t0) * 1000;
$peakMb = mem_mb(memory_get_peak_usage(true));
$impl = get_class($db);
kv('实现类', $impl);
kv('加载耗时', sprintf('%.1f ms', $loadMs));
kv('峰值内存', $peakMb . ' MB');
kv('节点/字符串', $db->nodeCount() . ' / ' . $db->stringCount());
rp($loadMs < 200, '加载耗时 < 200 ms', sprintf('%.1f ms', $loadMs));

/* ---------------------------------------------------------------- 3. 自洽性 */

echo "\n-- 3. 自洽性（字符串入口 vs 整数入口）--\n";
$n = 20000;
$seed = 987654321;
$bad = 0;
$firstBad = '';
for ($i = 0; $i < $n; $i++) {
    $seed = $seed * 48271 % 2147483647;
    $ip = ip4($seed);
    $a = $db->find($ip);
    $b = $db->findUint($seed);
    if ($a !== $b) {
        $bad++;
        if ($firstBad === '') {
            $firstBad = $ip;
        }
    }
}
rp($bad === 0, $n . ' 个随机 IP 两入口一致', $bad === 0 ? '' : $bad . ' 处不一致，首个 ' . $firstBad);

/* ---------------------------------------------------------------- 4. 非法输入 */

echo "\n-- 4. 非法输入 --\n";
$invalid = array('', '256.1.1.1', '1.2.3', '1.2.3.4.5', 'abc.def.ghi.jkl', '192.168.1.-1',
                 '::1', '1..2.3', '1.2.3.', '.1.2.3', '1.2.3.4 ', ' 1.2.3.4', '1.2.3.256',
                 '999.1.1.1', '0008.8.8.8');
$leak = array();
foreach ($invalid as $ip) {
    $r = $db->find($ip);
    if ($r !== '') {
        $leak[] = $ip . '=>' . $r;
    }
}
rp(count($leak) === 0, count($invalid) . ' 种非法输入返回空串', count($leak) ? implode(', ', $leak) : '');

/* ---------------------------------------------------------------- 5. 极端 IP */

echo "\n-- 5. 极端 IP --\n";
$extreme = array('0.0.0.0', '0.255.255.255', '127.0.0.1', '255.255.255.254', '255.255.255.255',
                 '8.8.8.8', '1.0.0.1', '1.10.11.12');
$crash = false;
foreach ($extreme as $ip) {
    $db->find($ip);   // 只要求不崩
}
rp(true, count($extreme) . ' 个极端 IP 未崩溃');

/* ---------------------------------------------------------------- 6. findField */

echo "\n-- 6. findField vs explode --\n";
$mismatch = 0;
$firstMismatch = '';
$seed = 246813579;
for ($i = 0; $i < 500; $i++) {
    $seed = $seed * 48271 % 2147483647;
    $ip = ip4($seed);
    $s = $db->find($ip);
    $parts = $s === '' ? array() : explode('|', $s);
    for ($f = 0; $f < 11; $f++) {
        $expect = isset($parts[$f]) ? $parts[$f] : '';
        $got = $db->findField($ip, $f);
        if ($got !== $expect) {
            $mismatch++;
            if ($firstMismatch === '') {
                $firstMismatch = $ip . '#' . $f . ' exp=[' . $expect . '] got=[' . $got . ']';
            }
        }
    }
}
if ($db->findField('1.2.3.4', -1) !== '' || $db->findField('1.2.3.4', 99) !== '') {
    $mismatch++;
}
rp($mismatch === 0, '500 IP × 11 字段逐槽位一致', $mismatch ? $firstMismatch : '');

/* ---------------------------------------------------------------- 7. 坏库 fail-closed */

echo "\n-- 7. 合成坏库 fail-closed --\n";
$TAB = "\t";
// 最小合法骨架：nodeCount=1，节点 0 的两个子指针由参数决定，字符串区 "hit\t"（2 条）
function synth($childA, $childB)
{
    return pack('V', 1)
        . str_repeat(pack('CCC', 0x00, 0x00, 0x00), 65536)          // 一级索引 -> 节点 0
        . pack('CCC', $childA, $childB, $childB) . pack('CCC', $childA, $childB, $childB)
        . 'hit' . "\t";
}

$cases = array();

// a) 自环：节点 0 的子指针指回节点 0，16 跳上限必须兜住
$loop = IpDbSearch::fromBytes(synth(0x00, 0x00));
$cases['环形节点返回空串'] = ($loop->findUint(0x01020304) === '');

// b) 节点区越界叶子：子指针 = 0x8000FF（叶子 index 255），但只有 2 条字符串
$leaf = IpDbSearch::fromBytes(synth(0x80, 0xFF));
$cases['节点区越界叶子返回空串'] = ($leaf->findUint(0x01020304) === '');

// c) 一级索引越界叶子：加载期就应拒绝（比查询期兜底更早）
$badFirst = pack('V', 1)
    . str_repeat(pack('CCC', 0x80, 0x00, 0xFF), 65536)
    . str_repeat("\0", 6) . 'hit' . $TAB;
$threw = false;
try {
    IpDbSearch::fromBytes($badFirst);
} catch (Exception $e) {
    $threw = true;
}
$cases['一级索引越界叶子抛异常'] = $threw;

// d) 截断
$threw = false;
try {
    IpDbSearch::fromBytes(substr(synth(0x00, 0x00), 0, 1000));
} catch (Exception $e) {
    $threw = true;
}
$cases['截断文件抛异常'] = $threw;

// e) 坏头（nodeCount 巨大）
$badHead = synth(0x00, 0x00);
$badHead[0] = chr(0xFF);
$badHead[1] = chr(0xFF);
$badHead[2] = chr(0xFF);
$badHead[3] = chr(0x00);
$threw = false;
try {
    IpDbSearch::fromBytes($badHead);
} catch (Exception $e) {
    $threw = true;
}
$cases['坏文件头抛异常'] = $threw;

// f) 末空串（文件以 \t 结尾）：必须返回 '' 而非 false（PHP 5.x 的 substr 陷阱）
$tail = pack('V', 1)
    . str_repeat(pack('CCC', 0x80, 0x00, 0x01), 65536)   // 指向 index 1 = 末空串
    . str_repeat("\0", 6)
    . 'hit' . $TAB;
$t = IpDbSearch::fromBytes($tail);
$r = $t->findUint(0x01020304);
$cases['末空串返回空串'] = ($r === '');

foreach ($cases as $name => $ok) {
    rp($ok, $name);
}

/* ---------------------------------------------------------------- 8. 实例池 */

echo "\n-- 8. 实例池 --\n";
$a = IpDbSearch::fromPath($dbPath);
$b = IpDbSearch::fromPath($dbPath);
rp($a === $b, '同路径返回同一实例');
$t0 = microtime(true);
for ($i = 0; $i < 1000; $i++) {
    IpDbSearch::fromPath($dbPath);
}
$poolMs = (microtime(true) - $t0) * 1000;
rp($poolMs < 50, '复用 1000 次 < 50 ms', sprintf('%.3f ms', $poolMs));

/* ---------------------------------------------------------------- 9. 泄漏 */

echo "\n-- 9. 反复建池/清池（泄漏）--\n";
$m0 = null;
for ($i = 0; $i < 200; $i++) {
    IpDbSearch::resetPool();
    IpDbSearch::fromPath($dbPath)->findUint(0x08080808);
    if ($i === 20) {
        $m0 = memory_get_usage(true);
    }
}
$m1 = memory_get_usage(true);
$grow = mem_mb($m1 - $m0);
rp($grow < 8, '180 轮后内存增量 < 8 MB', sprintf('%+.1f MB', $grow));

/* ---------------------------------------------------------------- 10. golden */

echo "\n-- 10. 基准向量 --\n";
$goldenPath = $dbPath . '.golden.php';
$items = null;

if ($writeGolden) {
    $items = array();
    $seed = 13579;
    for ($i = 0; $i < 400; $i++) {
        $seed = $seed * 48271 % 2147483647;
        $ip = ip4($seed);
        $items[$ip] = $db->find($ip);
    }
    $payload = "<?php\n// 自动生成，勿手改。由 release_check.php --write-golden 生成。\nreturn "
        . var_export(array(
            'dbSize' => filesize($dbPath),
            'nodeCount' => $db->nodeCount(),
            'stringCount' => $db->stringCount(),
            'items' => $items,
        ), true)
        . ";\n";
    if (@file_put_contents($goldenPath, $payload) === false) {
        rp(false, '写入基准文件', $goldenPath . ' 不可写');
    } else {
        rp(true, '写入基准文件', $goldenPath . '（' . count($items) . ' 条）');
    }
} elseif (is_file($goldenPath)) {
    $golden = @include $goldenPath;
    if (!is_array($golden) || !isset($golden['items'])) {
        rp(false, '读取基准文件', '格式不对');
    } elseif (!isset($golden['dbSize']) || $golden['dbSize'] !== filesize($dbPath)
        || !isset($golden['nodeCount']) || $golden['nodeCount'] !== $db->nodeCount()) {
        rp(null, '基准文件与当前 db 不匹配', '请重新生成: php release_check.php <db> --write-golden');
    } else {
        $bad = 0;
        $firstBad = '';
        foreach ($golden['items'] as $ip => $expect) {
            $got = $db->find($ip);
            if ($got !== $expect) {
                $bad++;
                if ($firstBad === '') {
                    $firstBad = $ip . ' exp=[' . $expect . '] got=[' . $got . ']';
                }
            }
        }
        rp($bad === 0, count($golden['items']) . ' 条基准向量一致', $bad ? $firstBad : '');
    }
} else {
    rp(null, '基准向量', '未生成（php release_check.php <db> --write-golden）');
}

/* ---------------------------------------------------------------- 汇总 */

echo "\n================ 汇总 ================\n";
printf("PASS %d   FAIL %d   SKIP %d\n", $GLOBALS['__pass'], $GLOBALS['__fail'], $GLOBALS['__skip']);
printf("PHP %s %s / %s / %.1f ms / %.1f MB\n",
    PHP_VERSION, PHP_INT_SIZE === 8 ? '64-bit' : '32-bit', $impl, $loadMs, $peakMb);

if ($GLOBALS['__fail'] === 0) {
    echo "\n结论: 本机（PHP " . PHP_VERSION . "）通过，可发版。\n";
    exit(0);
}
echo "\n结论: 有 " . $GLOBALS['__fail'] . " 项失败，请勿发版。\n";
exit(1);
