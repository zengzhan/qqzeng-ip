<?php

/**
 * 示例：在 ThinkPHP / Laravel 等框架里接入
 *
 * 核心只有一条：**注册成单例，不要在业务代码里反复 new**。
 * （本 SDK 内部有同路径实例池，重复 fromPath() 也不会重复加载，
 *   但显式注册成容器单例语义更清楚，也便于换 db 路径。）
 *
 * 框架不解决"每请求加载"的问题——它自己也是跑在 PHP-FPM 上、每请求新进程。
 * 它唯一能帮上忙的地方是"别重复加载"，而这一点 SDK 自己已经做了。
 *
 * 本文件是接入片段合集，不能直接运行。
 */

/* =====================================================================
 * 一、Laravel / Lumen
 * =====================================================================
 *
 * 1) 放到 app/Services/IpDbSearch.php 或直接用 composer 的 classmap 引入
 * 2) 在 app/Providers/AppServiceProvider.php 的 register() 里注册单例：
 */

/*
public function register()
{
    $this->app->singleton(\Qqzeng\Ip\IpDbSearch::class, function ($app) {
        $path = config('services.qzdb.path', base_path('data/qqzeng-ip-6.0-global.db'));
        return \Qqzeng\Ip\IpDbSearch::fromPath($path);
    });
}
*/

// 3) 业务里注入即可：
//
//    public function show(Request $request, \Qqzeng\Ip\IpDbSearch $db)
//    {
//        return response()->json([
//            'ip'   => $request->ip(),
//            'geo'  => $db->find($request->ip()),
//        ]);
//    }
//
// 4) config/services.php 增加：
//    'qzdb' => ['path' => env('QZDB_PATH', base_path('data/qqzeng-ip-6.0-global.db'))],


/* =====================================================================
 * 二、ThinkPHP 5.1 / 6.x
 * =====================================================================
 *
 * 1) 在 app/common.php（TP6）或 application/common.php（TP5）里放一个助手函数：
 */

/*
require_once __DIR__ . '/../extend/qzdb/src/IpDbSearch.php';

function ip_location($ip)
{
    static $db = null;
    if ($db === null) {
        $db = \Qqzeng\Ip\IpDbSearch::fromPath(config('app.qzdb_path'));
    }
    return $db->find($ip);
}
*/

// 2) config/app.php 增加：
//    'qzdb_path' => env('qzdb.path', root_path() . 'data/qqzeng-ip-6.0-global.db'),


/* =====================================================================
 * 三、无框架（纯 PHP / 老 CMS 插件）
 * =====================================================================
 *
 * 直接 require，然后用 getInstance()。同一次请求里调多少次都只加载一次。
 */

/*
require_once '/path/to/php/src/IpDbSearch.php';

$db = \Qqzeng\Ip\IpDbSearch::getInstance();
echo $db->find($_SERVER['REMOTE_ADDR']);
*/


/* =====================================================================
 * 四、中间件里按 IP 打地域标签（常见用法）
 * =====================================================================
 */

/*
class IpGeoMiddleware
{
    private $db;

    public function __construct(\Qqzeng\Ip\IpDbSearch $db)
    {
        $this->db = $db;          // 由容器注入，天然是单例
    }

    public function handle($request, Closure $next)
    {
        $geo = $this->db->find($request->ip());
        $parts = $geo === '' ? array() : explode('|', $geo);
        $request->attributes->set('geo', array(
            'country'  => isset($parts[1]) ? $parts[1] : '',
            'province' => isset($parts[2]) ? $parts[2] : '',
            'city'     => isset($parts[3]) ? $parts[3] : '',
            'isp'      => isset($parts[5]) ? $parts[5] : '',
        ));
        return $next($request);
    }
}
*/


/* =====================================================================
 * 五、反例：这些写法会让加载成本翻 N 倍
 * =====================================================================
 *
 * ❌ 每次查询都 fromPath（旧版每请求 343 ms，60 次就是 20 秒）
 *    foreach ($ips as $ip) {
 *        echo \Qqzeng\Ip\IpDbSearch::fromPath($path)->find($ip);
 *    }
 *    —— 本版有实例池兜底，但显式写成一次加载更清楚：
 *    $db = \Qqzeng\Ip\IpDbSearch::fromPath($path);
 *    foreach ($ips as $ip) { echo $db->find($ip); }
 *
 * ❌ 在构造函数/控制器里 new 一个"包装类"，而包装类里又 fromPath
 * ❌ 把 db 路径写成相对路径 + 依赖 getcwd()（CLI 与 FPM 的 cwd 不同，容易找不到）
 */
