# qqzeng-ip 6.0 PHP SDK（`.db` 格式）

单一文件、零扩展依赖、**PHP 5.4 ~ 8.x 通吃**，并按运行环境自动选择最优加载方式。

> 配套文档：
> - [../docs/API.md](../docs/API.md) — 完整 API 参考
> - [../docs/PHP_PERF_EVALUATION.md](../docs/PHP_PERF_EVALUATION.md) — 性能评估与选型依据

---

## 一、30 秒选型

| 你的环境 | 走哪条路 | 每请求加载 | 常驻内存 | 需要做什么 |
|:---|:---|---:|---:|:---|
| PHP **5.4 ~ 5.6**（老虚拟主机） | 缓冲模式 | 15.6 ms | 37 MB | 直接 `require src/IpDbSearch.php` |
| PHP **7.0 ~ 7.3** | 缓冲模式 | 15.6 ms | 37 MB | 同上 |
| PHP **7.4 ~ 8.x**，FFI 关闭 | 缓冲 + `.qidx` | **5.8 ms** | 37 MB | 同上，并把 `.qidx` 放到 db 旁边 |
| PHP **7.4 ~ 8.x**，FFI 开启 | **mmap 零拷贝** | **3.1 ms** | **6 MB** | 同上，SDK 自动切到 mmap |
| Swoole / FrankenPHP / RoadRunner | 常驻 worker | **≈ 0** | 33 MB/worker | 用 `examples/swoole.php` 的写法 |
| 已有 Redis / MySQL | 外置服务 | 0 | 0 | 见 [v2.0-dat/qqzeng-ip-redis](../../v2.0-dat/qqzeng-ip-redis) |

**你不需要改代码来切换**——`IpDbSearch::fromPath()` 内部会自动探测能力并选路。
上表只是让你知道"我这台机器大概会跑成什么样"。

跑一下自检就知道实际走的是哪条：

```bash
php check.php
```

```
PHP 8.6.0 (64-bit)  memory_limit=128M
数据库  : /path/qqzeng-ip-6.0-global.db (33.2 MB)
附带索引: 有 (.qidx 1.7 MB)
FFI     : 已启用
=> 选路: mmap 零拷贝模式
=> 实测: 加载 3.3 ms / 峰值 6.0 MB / 查询 2.2 M QPS
```

---

## 二、一分钟接入

```php
require '/path/to/php/src/IpDbSearch.php';

use Qqzeng\Ip\IpDbSearch;

$db = IpDbSearch::getInstance();          // 自动探测 db 路径
echo $db->find('8.8.8.8');
// 北美洲|美国|加利福尼亚州|山景城||谷歌公共DNS(GoogleDNS)||United States|US|-122.08385|37.38605
```

指定路径（推荐，避免自动探测的不确定性）：

```php
$db = IpDbSearch::fromPath('/path/to/qqzeng-ip-6.0-global.db');
echo $db->find('58.213.198.68');
```

想更省事，用统一入口 `qzdb.php`（提供全局助手函数 `qzdb()`）：

```php
require '/path/to/php/qzdb.php';

echo qzdb('8.8.8.8');                     // 一行搞定
```

`qzdb()` 会按以下顺序找 db：`QZDB_PATH` 环境变量 → 已注册路径 → 同目录 → `data/` → `dada/*/`。

---

## 三、按 PHP 版本选择（重点）

### PHP 5.4 ~ 5.6

**能用，不需要任何扩展。** 直接用 `src/IpDbSearch.php`。

- ✅ 语法层面已逐条规避 7.x 特性（无 `strict_types`、无标量类型、无 `...` 展开、无三参数 `unpack`）
- ✅ 不依赖 `filter` / `ctype` 扩展（IP 解析全部手写）
- ✅ 不用 `SplFixedArray`（PHP 5.x 内部仍是 HashTable，反而更占内存）
- ⚠️ 建议把 `.qidx` 一起放上（虽然 5.x 用不到 mmap，但能省 10 ms 的偏移表扫描）
- ⚠️ 32 位 PHP 也能用：`findUint()` 对负数入参做了掩码处理
- ❌ 用不了 mmap（FFI 是 7.4 才有的）

示例：[`examples/php54.php`](examples/php54.php)

### PHP 7.0 ~ 7.3

和 5.4 完全一样，走缓冲模式。这三个版本**没有** FFI，无法零拷贝。

- 如果你在这三个版本上仍然嫌慢，正确的做法是升级到 7.4+（顺带还能白拿 mmap），
  或者把 db 放到 tmpfs / 上常驻运行时。

示例：[`examples/php70.php`](examples/php70.php)

### PHP 7.4 ~ 8.x

**同一个文件，什么都不用改。** SDK 会自动判断能不能开 mmap：

```php
$db = IpDbSearch::fromPath($path);
var_dump(get_class($db));        // Qqzeng\Ip\IpDbSearchMmap 或 Qqzeng\Ip\IpDbSearch
var_dump(IpDbSearch::mmapAvailable());   // true / false
```

开 mmap 的条件（三个都要满足）：

1. PHP ≥ 7.4
2. `ffi` 扩展已装
3. `php.ini` 里 `ffi.enable = 1`（或 `On` / `true`）

> ⚠️ `ffi.enable` 默认值是 `preload`。这个值下**普通脚本不能调 FFI**，
> 必须显式改成 `1`。改完记得重启 PHP-FPM。
>
> 注意安全影响：`ffi.enable=1` 允许任意 PHP 代码调用 C 函数。如果主机有安全合规要求，
> 保持关闭即可——只是走缓冲模式（5.6 ms），不影响功能。

不想用 mmap 时：`IpDbSearch::disableMmap();`

示例：[`examples/php74.php`](examples/php74.php)

### PHP 8.x + 常驻运行时

如果跑 Swoole / FrankenPHP / RoadRunner，对象可以活在 worker 里，**跨请求复用**，
每请求成本趋近于 0。

```php
// worker 启动时加载一次
$db = IpDbSearch::fromPath($path);

// 每个请求里直接用，不再加载
$db->find($ip);
```

示例：[`examples/swoole.php`](examples/swoole.php)

---

## 四、性能数据（全球旗舰版 33.2 MB / 291 万节点）

| 模式 | 加载 | 常驻 | 查询吞吐 | 说明 |
|:---|---:|---:|---:|:---|
| 旧版（预解析 SplFixedArray） | 343 ms | 155 MB | 5.4 M QPS | 已淘汰 |
| 缓冲（无 `.qidx`） | 15.9 ms | 37 MB | 3.08 M QPS | PHP 5.4+ |
| 缓冲（有 `.qidx`） | 5.8 ms | 37.2 MB | 3.12 M QPS | PHP 5.4+ |
| mmap（有 `.qidx`） | **3.1 ms** | **6.0 MB** | 2.07 M QPS | PHP 7.4+ / FFI |

三种模式的**查询结果逐字节一致**（同一份 trie、同一套 16 跳上限与边界检查），
30 万随机查询 + 12 边界用例的 SHA-256 完全相同。

---

## 五、部署清单（发版必看）

1. **必须带两个文件**：`qqzeng-ip-6.0-global.db` + 同名 `.qidx`
   - `.qidx` 由 `php build_qidx.php <db路径>` 生成，1.7 MB，可随包分发
   - 少了它不会报错，只是加载从 5.8 ms 变 15.9 ms
2. **db 更新后必须重新生成 `.qidx`**
   - 索引头里带 db 文件长度和节点数，不匹配会自动忽略（不会返回错值），
     但会退回"现场构建"（15.9 ms）
3. **不要在服务运行中原地覆盖 db**
   - mmap 模式下文件被替换/截断会 SIGBUS
   - 正确做法：写 `xxx.db.tmp` → `rename()` 原子替换
4. **内存**：峰值约 37 MB（缓冲模式）/ 6 MB（mmap 模式）
   - `memory_limit` 建议 ≥ 64M；SDK 会自动 `ini_set` 抬高，但被 `disable_functions` 禁用时需手动配
5. **权限**：db 与 `.qidx` 只需**读**权限，不需要写
6. **发版前在目标宿主机上跑一次自检**（见下）

### 发版前自检：一条命令闭环

```bash
# 打包时生成一次基准向量（400 条 IP → 结果），随包分发
php release_check.php /path/qqzeng-ip-6.0-global.db --write-golden

# 在目标宿主机上跑（PHP 5.4 ~ 8.x 通用，无需网络、无需写盘）
php release_check.php /path/qqzeng-ip-6.0-global.db
```

```
[PASS] 加载耗时 < 200 ms                5.5 ms
[PASS] 20000 个随机 IP 两入口一致
[PASS] 15 种非法输入返回空串
[PASS] 8 个极端 IP 未崩溃
[PASS] 500 IP × 11 字段逐槽位一致
[PASS] 环形节点返回空串
[PASS] 节点区越界叶子返回空串
[PASS] 一级索引越界叶子抛异常
[PASS] 截断文件抛异常
[PASS] 坏文件头抛异常
[PASS] 末空串返回空串
[PASS] 同路径返回同一实例
[PASS] 复用 1000 次 < 50 ms             0.049 ms
[PASS] 180 轮后内存增量 < 8 MB          +0.0 MB
[PASS] 400 条基准向量一致

PASS 15   FAIL 0   SKIP 0
结论: 本机（PHP 8.6.0）通过，可发版。
```

退出码 `0` = 可发版，`1` = 有失败项。建议在 **5.6 / 7.4 / 8.x** 各跑一次，
输出全 PASS 即视为该版本闭环。

> `.golden.php` 与 db 强绑定（头部记了文件长度和节点数）。db 换版后必须重新
> `--write-golden`，否则自检会给出 `SKIP`（不会误报失败，也不会漏检其它项）。

---

## 六、常见问题

**Q：PHP 变量是页面级的，是不是每次查询都要初始化？**
不是。**一个请求只加载一次**（`fromPath()` 同路径返回同一实例，实测 70 ns），
一个页面查 1000 个 IP 也只付一次加载成本。但**每个请求都要加载一次**——
这是 PHP 的 share-nothing 模型决定的，`static` 和单例在请求结束时会全部销毁，
`opcache` 只缓存字节码、不缓存变量。

**Q：客户反馈一次要 20 秒？**
旧版每请求 343 ms / 155 MB，慢机器上叠加冷页缓存、内存换页、CPU 限速会放大到几十秒。
最狠的一种是"循环里反复 `fromPath()`"——60 次就是 20 秒。本版把加载降到 5.6 ms，
并且同路径实例池把"反复 new"这条路彻底堵死。先跑 `php check.php` 确认实际数字。

**Q：要不要上框架？**
不需要，也没用。Laravel / ThinkPHP 跑在 FPM 上同样是每请求新进程，还要多一层 bootstrap，
只会更慢。能真正"只加载一次"的只有常驻运行时（Swoole / FrankenPHP / RoadRunner）。

**Q：32 位 PHP 能用吗？**
能。`ip2long()` 在 32 位平台对 `>= 128.0.0.0` 返回负数，本 SDK 不依赖它的符号位——
`find()` 内部直接按 `(前16位, 后16位)` 两段处理，`findUint()` 对负数入参做掩码。
注意：不要用 `fastParseIp($ip) < 0` 判断 IP 是否合法（32 位下合法 IP 也可能是负数）。

**Q：能不能只装一个文件？**
核心就一个 `src/IpDbSearch.php`。`IpDbSearchMmap.php` 是可选的加速层，
没有它也能正常跑（自动回退缓冲模式）。`qzdb.php` / `examples/` / `check.php` 都是可选的。

**Q：ThinkPHP / Laravel 怎么接？**
见 [`examples/framework.php`](examples/framework.php)：注册成容器单例或全局助手即可，
关键是**不要在每次请求里 new 第二次**。

---

## 七、目录结构

```
php/
├── README.md                  ← 本文档
├── qzdb.php                   ← 统一入口（可选，提供 qzdb() 助手）
├── check.php                  ← 环境自检（选路结果 + 实测性能）
├── release_check.php          ← 发版自检（15 项 PASS/FAIL + 基准向量）
├── build_qidx.php             ← 生成 <db>.qidx 附带索引
├── test.php                   ← 冒烟测试（含断言）
├── verify.php                 ← 全量对账工具（内部用）
├── src/
│   ├── IpDbSearch.php         ← 核心（PHP 5.4+，必须）
│   ├── IpDbSearchMmap.php     ← mmap 零拷贝层（PHP 7.4+，条件加载，可选）
│   └── IpDbSearchOptimized.php← 历史别名（仅向后兼容）
└── examples/
    ├── php54.php              ← PHP 5.4 ~ 5.6
    ├── php70.php              ← PHP 7.0 ~ 7.3
    ├── php74.php              ← PHP 7.4 ~ 8.x（自动 mmap）
    ├── framework.php          ← ThinkPHP / Laravel 接入
    ├── swoole.php             ← Swoole / FrankenPHP 常驻
    └── batch.php              ← 批量查询（CSV 导入 / 离线跑批）
```

---

## 八、API 速查

```php
IpDbSearch::getInstance()                  // 单例 + 自动探测路径
IpDbSearch::fromPath($path, $strict=false) // 指定路径；同路径复用同一实例
IpDbSearch::fromPathMmap($path)            // 强制 mmap，条件不满足直接抛异常
IpDbSearch::fromBytes($bytes)              // 从内存字节构造
IpDbSearch::verify($path)                  // 离线全量校验（部署后自检）
IpDbSearch::buildIndex($path)              // 生成 <db>.qidx
IpDbSearch::mmapAvailable()                // 当前环境是否会走 mmap
IpDbSearch::disableMmap()                  // 强制走缓冲模式
IpDbSearch::resetPool()                    // 清空实例池（测试用）

$db->find('8.8.8.8')                       // 字符串查询，未命中/非法返回 ''
$db->findUint(0x08080808)                  // 整数查询，省去 IP 解析
$db->findField('8.8.8.8', 3)               // 直取单字段（0=大洲 … 3=市），不分配数组
$db->nodeCount() / $db->stringCount()      // 调试信息
```

返回字段（`|` 分隔，11 段）：

```
 continent | country | province | city | district | isp | areaCode | countryEn | isoCode | longitude | latitude
```
