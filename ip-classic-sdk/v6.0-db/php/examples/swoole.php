<?php

/**
 * 示例：Swoole / FrankenPHP / RoadRunner 常驻 worker
 *
 * 运行: php examples/swoole.php [db路径]        （需要装 swoole 扩展）
 *
 * 这是唯一能真正"只加载一次"的方案：worker 启动时加载，之后每个请求直接查。
 * 每请求成本 ≈ 0（只剩查询本身的 0.3~0.5 µs）。
 *
 * 代价（务必评估）：
 *   - 内存：缓冲模式每个 worker 一份 37 MB。8 个 worker = 300 MB。
 *     **开了 mmap 则所有 worker 共享同一份页缓存**，额外内存只有几 MB。
 *     所以「常驻 + mmap」是最省内存的组合。
 *   - 热更新：改代码要 reload worker；换 db 要重建实例。
 *   - 协程安全：本 SDK 查询路径**只读**，多协程并发安全，不需要加锁。
 *   - 共享主机装不了扩展，这条只适合独立服务器 / 容器。
 */

require dirname(__FILE__) . '/../src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

$dbPath = isset($argv[1]) ? $argv[1] : IpDbSearch::findDbPath();
if ($dbPath === null) {
    exit("找不到数据库，请显式传入路径: php examples/swoole.php /path/to/qqzeng-ip-6.0-global.db\n");
}

if (!extension_loaded('swoole')) {
    echo "未安装 swoole 扩展。核心写法如下（放到你的 worker 启动回调里）：\n\n";
    echo "<?php\n";
    echo "require '/path/to/php/src/IpDbSearch.php';\n\n";
    echo "// ① worker 启动时加载一次\n";
    echo "\$http->on('WorkerStart', function (\$server) {\n";
    echo "    \$server->db = \\Qqzeng\\Ip\\IpDbSearch::fromPath('" . addslashes($dbPath) . "');\n";
    echo "});\n\n";
    echo "// ② 每个请求只查，不再加载\n";
    echo "\$http->on('request', function (\$request, \$response) use (\$http) {\n";
    echo "    \$ip  = \$request->server['remote_addr'];\n";
    echo "    \$geo = \$http->db->find(\$ip);\n";
    echo "    \$response->header('Content-Type', 'application/json');\n";
    echo "    \$response->end(json_encode(array('ip' => \$ip, 'geo' => \$geo)));\n";
    echo "});\n\n";
    echo "FrankenPHP: 在 Caddyfile 开 worker 模式，把上面 ① 放到 worker 脚本的循环外即可。\n";
    exit(0);
}

$http = new Swoole\Http\Server('0.0.0.0', 9501);
$http->set(array(
    'worker_num'  => 4,
    'max_request' => 0,     // 常驻，不因请求数重启
));

// ① 每个 worker 启动时加载一次
$http->on('WorkerStart', function ($server, $workerId) use ($dbPath) {
    $t0 = microtime(true);
    $server->db = IpDbSearch::fromPath($dbPath);
    fprintf(
        STDERR,
        "[worker %d] %s loaded in %.1f ms, peak %.1f MB\n",
        $workerId,
        get_class($server->db),
        (microtime(true) - $t0) * 1000,
        memory_get_peak_usage(true) / 1048576
    );
});

// ② 每个请求只查
$http->on('request', function ($request, $response) use ($http) {
    $ip = isset($request->server['remote_addr']) ? $request->server['remote_addr'] : '';
    $geo = $http->db->find($ip);
    $response->header('Content-Type', 'application/json');
    $response->end(json_encode(array('ip' => $ip, 'geo' => $geo)));
});

echo "listening on 0.0.0.0:9501\n";
$http->start();
