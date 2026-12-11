# qqzeng-ip 6.0 API 参考文档

## 概述

本文档详细介绍qqzeng-ip 6.0在8种编程语言中的API使用方法。所有语言版本都遵循相同的接口设计，确保跨语言的一致性。

每门语言均提供三类构造方式（按各语言惯用命名）：

| 能力 | 说明 |
|------|------|
| 单例 | 自动探测数据库路径，进程内共享一个实例 |
| 指定路径 | 多实例 / 多数据集场景 |
| 字节流 | 从内存构造（网络下载、加密分发等场景） |

**数据库路径自动探测顺序**（单例与无参构造）: 当前目录 → `data/` → `../data/`、`../../data/` 等上级目录 → 仓库 `dada/全球旗舰版-*/`（全局库文件名 `qqzeng-ip-6.0-global.db`）。

**查询入口**（所有语言一致）: 字符串查询 `find(ip)` + 整数查询（省去 IP 解析，高并发推荐）。未命中或非法 IP 一律返回空串 `""`（fail-closed）。

## C 语言 API

### 初始化

#### `ipdb_init()`
```c
ipdb_search_t* ipdb_init(const char *db_path);
```

**参数**:
- `db_path`: 数据库文件路径

**返回值**:
- 成功: 返回`ipdb_search_t*`指针
- 失败: 返回`NULL`

**示例**:
```c
ipdb_search_t *ctx = ipdb_init("qqzeng-ip-6.0-global.db");
if (!ctx) {
    printf("Failed to load database\n");
    return -1;
}
```

#### `ipdb_init_default()`
```c
ipdb_search_t* ipdb_init_default(void);
```
按上述探测顺序自动定位数据库，失败返回 `NULL`。

#### `ipdb_init_bytes()`
```c
ipdb_search_t* ipdb_init_bytes(const unsigned char *data, size_t len);
```
从内存字节流构造（复制并解析，调用方缓冲随即可释放）。

### 查询

#### `ipdb_find()`
```c
const char* ipdb_find(ipdb_search_t *ctx, const char *ip);
```

**参数**:
- `ctx`: 数据库上下文指针
- `ip`: IP地址字符串 (如 "8.8.8.8")

**返回值**:
- 成功: 返回地理位置字符串指针
- 失败: 返回空字符串""

**示例**:
```c
const char* result = ipdb_find(ctx, "8.8.8.8");
printf("Location: %s\n", result);
```

#### `ipdb_find_uint()`
```c
const char* ipdb_find_uint(ipdb_search_t *ctx, uint32_t ip_int);
```

**参数**:
- `ctx`: 数据库上下文指针
- `ip_int`: 32位无符号IP整数

**返回值**:
- 成功: 返回地理位置字符串指针
- 失败: 返回空字符串""

**示例**:
```c
uint32_t ip = 0x08080808;  // 8.8.8.8
const char* result = ipdb_find_uint(ctx, ip);
printf("Location: %s\n", result);
```

### 资源释放

#### `ipdb_free()`
```c
void ipdb_free(ipdb_search_t *ctx);
```

**参数**:
- `ctx`: 数据库上下文指针

**示例**:
```c
ipdb_free(ctx);
```

## Rust API

### 初始化

#### `IpDbSearch::instance()`
```rust
pub fn instance() -> &'static IpDbSearch
```

**返回值**: 返回全局单例引用（自动探测路径，加载失败 panic）

**示例**:
```rust
use qqzeng_ip::IpDbSearch;

let searcher = IpDbSearch::instance();
```

#### `IpDbSearch::from_path()` / `from_bytes()`
```rust
pub fn from_path<P: AsRef<Path>>(path: P) -> Result<Self, std::io::Error>
pub fn from_bytes(data: Vec<u8>) -> Result<Self, std::io::Error>
```
多实例 / 字节流构造；非法文件返回 `Err`（fail-closed）。另有 `new()` 等价于自动探测的 `from_path`。

### 查询

#### `find()`
```rust
pub fn find(&self, ip: &str) -> &str
```

**参数**:
- `ip`: IP地址字符串切片

**返回值**: 返回地理位置字符串切片

**示例**:
```rust
let location = searcher.find("8.8.8.8");
println!("Location: {}", location);
```

#### `find_uint()`
```rust
pub fn find_uint(&self, prefix: u16, suffix: u16) -> &str
```

**参数**:
- `prefix`: IP地址前16位
- `suffix`: IP地址后16位

**返回值**: 返回地理位置字符串切片

**示例**:
```rust
let location = searcher.find_uint(0x0808, 0x0808);
println!("Location: {}", location);
```

#### `find_uint32()`
```rust
pub fn find_uint32(&self, ip_int: u32) -> &str
```
完整 uint32 整数查询（`find_uint(prefix, suffix)` 的兼容包装）。

## Go API

### 初始化

#### `ipdb.Instance()`
```go
func Instance() (*IpDbSearch, error)
```

**返回值**:
- 成功: 返回`*IpDbSearch`和`nil`
- 失败: 返回`nil`和错误信息

**示例**:
```go
searcher, err := ipdb.Instance()
if err != nil {
    log.Fatal(err)
}
```

#### `ipdb.New()` / `NewFromPath()` / `NewFromBytes()`
```go
func New() (*IpDbSearch, error)                       // 自动探测
func NewFromPath(path string) (*IpDbSearch, error)    // 指定路径
func NewFromBytes(data []byte) (*IpDbSearch, error)   // 字节流
```

### 查询

#### `Find()`
```go
func (searcher *IpDbSearch) Find(ip string) string
```

**参数**:
- `ip`: IP地址字符串

**返回值**: 返回地理位置字符串

**示例**:
```go
location := searcher.Find("8.8.8.8")
fmt.Printf("Location: %s\n", location)
```

#### `FindUint()`
```go
func (searcher *IpDbSearch) FindUint(prefix, suffix uint16) string
```

**参数**:
- `prefix`: IP地址前16位
- `suffix`: IP地址后16位

**返回值**: 返回地理位置字符串

**示例**:
```go
location := searcher.FindUint(0x0808, 0x0808)
fmt.Printf("Location: %s\n", location)
```

#### `FindUint32()`
```go
func (searcher *IpDbSearch) FindUint32(ip uint32) string
```
完整 uint32 整数查询（推荐，单次调用完成整棵查找）。

## Java API

### 初始化

#### `IpDbSearch.getInstance()`
```java
public static IpDbSearch getInstance()
```

**返回值**: 返回全局单例实例（JDK 8+ 兼容）

**示例**:
```java
import com.qqzeng.ip.IpDbSearch;

IpDbSearch searcher = IpDbSearch.getInstance();
```

#### `new IpDbSearch(String)` / `IpDbSearch.fromBytes(byte[])`
```java
public IpDbSearch(String dbPath)   // 指定路径
public static IpDbSearch fromBytes(byte[] data)   // 字节流
```

### 查询

#### `find()`
```java
public String find(String ip)
```

**参数**:
- `ip`: IP地址字符串

**返回值**: 返回地理位置字符串

**示例**:
```java
String location = searcher.find("8.8.8.8");
System.out.println("Location: " + location);
```

#### `findUint()`
```java
public String findUint(int ipInt)
```
整数查询（`ipInt` 按 uint32 语义解释），省去字符串解析。

## Node.js API

包名 `qqzeng-ip-db`，同时发布 CommonJS / ESM 双入口与 TypeScript 定义 (`lib/IpDbSearch.d.ts`)。

### 初始化

#### `IpDbSearch.getInstance()`
```javascript
static getInstance(): IpDbSearch
```

**返回值**: 返回全局单例实例

**示例**:
```javascript
// CJS
const { IpDbSearch } = require('qqzeng-ip-db');
const searcher = IpDbSearch.getInstance();

// ESM (默认导出即类本身)
import IpDbSearch from 'qqzeng-ip-db';
const searcher = IpDbSearch.getInstance();
```

#### `new IpDbSearch(dbPath)` / `IpDbSearch.fromBytes()`
```javascript
new IpDbSearch(dbPath?: string): IpDbSearch       // 指定路径 (缺省自动探测)
static fromBytes(buf: Buffer | Uint8Array): IpDbSearch
```
多实例构造；非法文件抛异常（fail-closed）。

### 查询

#### `find()`
```javascript
find(ip: string): string
```

**参数**:
- `ip`: IP地址字符串

**返回值**: 返回地理位置字符串

**示例**:
```javascript
const location = searcher.find("8.8.8.8");
console.log(`Location: ${location}`);
```

#### `findUint()`
```javascript
findUint(ip: number): string
```

**参数**:
- `ip`: 32位无符号IP整数

**返回值**: 返回地理位置字符串

**示例**:
```javascript
const location = searcher.findUint(0x08080808);
console.log(`Location: ${location}`);
```

## .NET API

### 初始化

#### `IpDbSearch.Instance`
```csharp
public static IpDbSearch Instance { get; }
```

**返回值**: 返回全局单例实例

**示例**:
```csharp
using qqzengIp;

var searcher = IpDbSearch.Instance;
```

#### `IpDbSearch.FromPath()` / `FromBytes()`
```csharp
public static IpDbSearch FromPath(string path)
public static IpDbSearch FromBytes(byte[] data)
```
多实例构造；目标框架 netstandard2.0 与 net10.0 双发行。

### 查询

#### `Find()`
```csharp
public string Find(string ip)
```

**参数**:
- `ip`: IP地址字符串

**返回值**: 返回地理位置字符串

**示例**:
```csharp
string location = searcher.Find("8.8.8.8");
Console.WriteLine($"Location: {location}");
```

#### `Find()`
```csharp
public string Find(uint ip)
```

**参数**:
- `ip`: 32位无符号IP整数

**返回值**: 返回地理位置字符串

**示例**:
```csharp
string location = searcher.Find(0x08080808);
Console.WriteLine($"Location: {location}");
```

## PHP API

命名空间 `Qqzeng\Ip`，**PHP 5.4+ ~ 8.x**，单一文件，零扩展依赖。

> 为兼容老版本 PHP，源码**不使用** `declare(strict_types)`、标量类型声明、
> 返回类型、`...` 参数展开、三参数 `unpack`，也不依赖 `filter` / `ctype` 扩展。
> 因此本文档中的签名省略了类型标注（实际运行行为不变）。

### 初始化

#### `IpDbSearch::getInstance()`
```php
public static function getInstance()
```

**返回值**: 返回全局单例实例

**示例**:
```php
use Qqzeng\Ip\IpDbSearch;

$searcher = IpDbSearch::getInstance();
```

#### `IpDbSearch::fromPath()` / `IpDbSearch::fromBytes()`
```php
public static function fromPath($dbPath, $strict = false)
public static function fromBytes($bytes, $strict = false)
```
多实例构造；非法文件抛 `RuntimeException`。

- `fromPath()` 对**同一路径**返回同一个实例（内部实例池），循环里反复调用不会重复读盘/解析。
- `$strict = true` 时在加载期做全量节点校验（O(节点数)，全球库约 +180ms）。
  默认关闭——查询路径本身有 16 跳上限与边界检查，仍是 fail-closed。
  需要完整校验请用离线入口 `IpDbSearch::verify($path)`。

> 历史类名 `IpDbSearchOptimized` 保留为**弃用别名**（继承转发，行为与
> `IpDbSearch` 完全一致），仅用于向后兼容。

#### `IpDbSearch::buildIndex()`
```php
public static function buildIndex($dbPath)
```
生成 `<db>.qidx` 附带索引（部署/打包时跑一次，也可用 `php build_qidx.php <db>`）。

SDK 加载时若发现同名 `.qidx` 且头部记录的 db 长度 / 节点数匹配，就直接读取
偏移表，跳过 21 万次 `strpos` 扫描——加载从 15ms 降到 **5.5ms**。
文件缺失、截断、魔数错、与 db 不匹配时**自动忽略并回退**，不影响结果正确性。
db 文件更新后需重新生成。

#### `IpDbSearch::mmapAvailable()` / `disableMmap()` / `fromPathMmap()`
```php
public static function mmapAvailable()
public static function disableMmap()
public static function fromPathMmap($dbPath)
```
`mmapAvailable()` 返回当前环境是否会自动启用 mmap 零拷贝加速层
（条件：PHP ≥ 7.4 + `ffi` 扩展 + `ffi.enable` 允许 + 存在 `.qidx`）。
`disableMmap()` 强制走缓冲模式（排障用）。
`fromPathMmap()` 强制 mmap，任何前置条件不满足都**抛 `RuntimeException`**（不静默回退），
用于压测/运维确认"我确实跑在 mmap 上"。

启用时加载 **3.3ms / 常驻 6MB**，且**完全不读那 33MB 文件**（只按需缺页读到的
约 17 个节点）；代价是查询吞吐从 3.55M 降到 2.2M QPS。查询结果与缓冲模式逐字节一致。

#### 加载策略：请求级加载，查询级复用

PHP 变量是**请求级**的：一次请求一个全新执行环境，`static` / 单例在请求结束时全部销毁，
`opcache` 只缓存字节码、不缓存变量。所以：

- **一个请求只加载一次**（`fromPath()` 同路径返回同一实例，实测 70ns）；
- **每个请求都要加载一次**——这是 PHP 的模型，不是 SDK 的实现问题。

| 模式 | 每请求加载 | 常驻 | 查询吞吐 | 条件 |
|:---|---:|---:|---:|:---|
| 缓冲 + `.qidx` | 5.8 ms | 37.2 MB | 3.12 M QPS | 默认，PHP 5.4+ 通吃 |
| 缓冲（无 `.qidx`） | 15.9 ms | 37 MB | 3.08 M QPS | 没放附带索引 |
| mmap + `.qidx` | 3.1 ms | 6.0 MB | 2.07 M QPS | PHP ≥7.4 且 FFI 开启 |

要跨请求复用只有三条路：mmap 零拷贝（已内置）、常驻运行时（Swoole /
FrankenPHP / RoadRunner）、外置服务（Redis / MySQL）。
**升级框架不会改善这一项。**

### 查询

#### `find()`
```php
public function find($ip)
```

**参数**:
- `$ip`: IP地址字符串

**返回值**: 返回地理位置字符串

**示例**:
```php
$location = $searcher->find("8.8.8.8");
echo "Location: " . $location . "\n";
```

#### `findUint()`
```php
public function findUint($ipInt)
```
整数查询，省去字符串解析。

> 32 位 PHP 上 `>= 128.0.0.0` 的 uint32 会以负数表示，`findUint()` 内部按掩码
> 取高低 16 位，负数入参同样正确。注意不要用 `fastParseIp($ip) < 0` 判非法 IP。

#### `findField()`
```php
public function findField($ip, $index)
```
直接取单个字段，不 `explode` 整串（省一次数组分配）。

`$index` 为 0-based，`0=continent 1=country 2=province 3=city 4=district
5=isp 6=areaCode 7=countryEn 8=isoCode 9=longitude 10=latitude`。
越界、负下标、空字段一律返回 `''`，与 `explode('|', $db->find($ip))[$index]` 逐槽位一致。

## Python API

包 `qqzeng_ip.ipdb`，Python 3.8+，零依赖。

### 初始化

#### `__init__()`
```python
def __init__(self, db_path: str | None = None)
```
无参 = 单例 + 自动探测；传路径则加载指定文件（同路径重复构造复用单例，兼容旧版语义）。

**示例**:
```python
from qqzeng_ip.ipdb import IpDbSearch

searcher = IpDbSearch()
searcher = IpDbSearch("/path/to/qqzeng-ip-6.0-global.db")
```

#### `IpDbSearch.from_bytes()`
```python
@classmethod
def from_bytes(cls, data: bytes) -> IpDbSearch
```
从内存字节流构造独立实例（不经过单例）。

### 查询

#### `find()`
```python
def find(self, ip: str) -> str
```

**参数**:
- `ip`: IP地址字符串

**返回值**: 返回地理位置字符串

**示例**:
```python
location = searcher.find("8.8.8.8")
print(f"Location: {location}")
```

#### `find_uint()`
```python
def find_uint(self, ip_int: int) -> str
```
整数查询（0..4294967295），省去字符串解析；另有模块级 `fast_parse_ip(ip)` 严格解析（非法返回 -1）。

## 返回数据格式

所有API都返回相同格式的地理位置字符串：

### 标准格式
```
大洲|国家|省份|城市|区县|ISP|行政区码|国家英文名|ISO代码|经度|纬度
```

### 字段说明

| 字段 | 说明 | 示例 |
|------|------|------|
| 大洲 | 地理大洲 | 亚洲 |
| 国家 | 国家或地区名称 | 中国 |
| 省份 | 省级行政区 | 广东省 |
| 城市 | 城市名称 | 深圳市 |
| 区县 | 区县级名称 | 南山区 |
| ISP | 互联网服务提供商 | 中国电信 |
| 行政区码 | 中国行政区划代码 | 440300 |
| 国家英文名 | 国家英文名称 | China |
| ISO代码 | ISO 3166-1国家代码 | CN |
| 经度 | 地理经度 | 114.0579 |
| 纬度 | 地理纬度 | 22.5431 |

### 示例返回

```
亚洲|中国|广东省|深圳市|南山区|中国电信|440300|China|CN|114.0579|22.5431
```

## 错误处理

### 常见错误情况

1. **无效IP地址**：返回空字符串`""`
2. **数据库文件不存在**：初始化时抛出异常
3. **数据库文件损坏**：初始化时抛出异常
4. **IPv6地址**：当前版本不支持，返回空字符串

### 推荐处理方式

```c
// C语言示例
const char* result = ipdb_find(ctx, ip);
if (strlen(result) == 0) {
    // 处理查询失败
    return handle_error(ip);
}
```

```java
// Java示例
String result = searcher.find(ip);
if (result.isEmpty()) {
    // 处理查询失败
    return handleError(ip);
}
```

## 性能优化

### 高性能查询

1. **优先使用整数查询接口**：
   - C: `ipdb_find_uint()`
   - Go: `FindUint32()` / `FindUint()`
   - Rust: `find_uint32()` / `find_uint()`
   - Java: `findUint()`
   - C#: `Find(uint)`
   - Node.js: `findUint()`
   - Python: `find_uint()`
   - PHP: `findUint()`

2. **避免重复初始化**：使用单例模式

3. **批量查询优化**：
   ```c
   // 预转换IP为整数
   uint32_t ip_int = inet_addr(ip_str);
   const char* result = ipdb_find_uint(ctx, ip_int);
   ```

### 内存管理

1. **C语言**：
   - 不要释放返回的字符串指针
   - 使用`ipdb_free()`释放资源

2. **托管语言**：
   - 自动内存管理，无需手动释放

## 最佳实践

### 线程安全

所有语言实现都是线程安全的：

```java
// Java示例 - 多线程使用
ExecutorService executor = Executors.newFixedThreadPool(10);
for (int i = 0; i < 100; i++) {
    executor.submit(() -> {
        String location = searcher.find("8.8.8.8");
        // 处理结果
    });
}
```

```go
// Go示例 - 协程并发
var wg sync.WaitGroup
for i := 0; i < 100; i++ {
    wg.Add(1)
    go func() {
        defer wg.Done()
        location := searcher.Find("8.8.8.8")
        // 处理结果
    }()
}
wg.Wait()
```

### 错误处理

```python
# Python示例
try:
    searcher = IpDbSearch()
except Exception as e:
    print(f"Failed to initialize: {e}")
    return

location = searcher.find(ip)
if not location:
    print(f"IP not found: {ip}")
else:
    print(f"Location: {location}")
```

## 版本兼容性

### API版本

- **v6.0**: 当前版本，稳定的API
- **v5.x**: 旧版本，API不兼容

### 数据库版本

- **v6.0**: 当前数据库格式
- **v5.x**: 旧格式，不兼容

## 故障排除

### 常见问题

1. **编译错误**：
   - 确保使用支持的编译器版本
   - 检查依赖库是否安装

2. **运行时错误**：
   - 检查数据库文件路径
   - 确认文件权限

3. **性能问题**：
   - 使用整数查询接口
   - 检查系统缓存设置

### 调试工具

```c
// C语言调试宏
#define DEBUG_IP_SEARCH 1

#if DEBUG_IP_SEARCH
printf("IP: %s, Result: %s\n", ip, result);
#endif
```

---

**文档版本**: 6.0.1 (2026-10-25, 补充 from_path/from_bytes、整数查询与路径探测)
**最后更新**: 2026-01-06  
**维护者**: qqzeng-ip团队