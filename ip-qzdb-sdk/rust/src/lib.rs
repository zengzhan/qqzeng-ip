//! QZDB 离线 IP 地理定位数据库 Rust 读取器。
//!
//! 设计要点（对齐 API_CONTRACT.md v2.4 与认证参考实现 Java/C#）：
//! - 不可变快照 + 原子替换（[`arc_swap::ArcSwap`]），查询路径对快照只读、无锁、热更新线程安全。
//! - 线程本地 4 路组相联 GeoInfo 解码缓存：命中路径对共享状态零写入，随核数线性扩展。
//! - 零全局内存泄漏：池字符串随快照生命期持有（`Arc<str>`），
//!   快照与响应释放时自动回收，完全消除旧版 `Box::leak` 进程级驻留；
//!   数字/浮点字段在栈缓冲内格式化为 `FieldVal` 内联值（6 位小数、NaN/Inf → ""）。
//! - SENTINEL 哨兵位在 Trie 返回 row_id 时即剥离。
//!
//! 内存语义注意：池字符串与各快照的元信息（字段名表/norm_map/数值索引）随
//! 快照引用自动释放，`reload`/`rebuild` 安全回收旧快照内存，零全局泄漏。

// unsafe 仅存在于两处：map_file()（mmap 底层构造）与 find_*_ref_snap()（零拷贝借用寿命解绑，
//!   SAFETY 论证见函数文档；两者均不改变对外 API 的安全暴露面；它被封装在 map_file() 中，
// 对外仍提供完全安全的读取 API。
#![deny(unsafe_op_in_unsafe_fn)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use arc_swap::ArcSwap;
#[cfg(not(target_arch = "wasm32"))]
use memmap2::{Mmap, MmapOptions};

pub mod agent_schema;
pub mod bitmask;
pub use bitmask::IpAttrFlags;

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

const SENTINEL: u32 = 0x80000000;
const SENTINEL_MASK_31: u32 = 0x7FFFFFFF;

/// GeoInfo 线程本地解码缓存（4 路组相联，每线程一份，行体按需懒分配）。
/// 慢速命中路径全在本核私有内存，快照/共享状态零写入——多线程目标是
/// 纯读扩展（对齐 C/Go/C# 的 GC/指针语义）。
///
/// 相联性选型：直映射下，基准池（4096 条 IP）对 entry_id 低位取模会撞出
/// ~C(4096,2)/16384 ≈ 512 对结构性碰撞，对撞条目互相驱逐导致其查询全部
/// 落入 miss+重建路径。64 位乘法散列打散 entry 序列后 4 路供位，25% 装载
/// 下期望 miss ≈ (0.25)⁴ ≈ 0.4%（实测热流 miss% 0.006%@600M ops），热池
/// 命中即等于 sequential 级速度；重建路径（值语义去共享化后）本身也无
/// 共享状态写入。
#[cfg(not(target_arch = "wasm32"))]
const LOCAL_GEO_LINES: usize = 1 << 14;
#[cfg(target_arch = "wasm32")]
const LOCAL_GEO_LINES: usize = 1 << 10;
const LOCAL_GEO_WAYS: usize = 4;

/// 快照代次：进程内单调递增，作为线程本地缓存键的前半段。
/// reload/重建出的新快照拿到新 generation，旧代缓存项永不复用（杜绝地址 ABA。
/// 仅用指针判代不行：旧快照释放后分配器可能把同一地址交给新快照）。
static GEO_SNAPSHOT_GEN: AtomicU64 = AtomicU64::new(1);
fn next_geo_gen() -> u64 {
    GEO_SNAPSHOT_GEN.fetch_add(1, Ordering::Relaxed)
}

enum DataStorage {
    Owned(Arc<Vec<u8>>),
    #[cfg(not(target_arch = "wasm32"))]
    Mapped(Arc<Mmap>),
}

impl DataStorage {
    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            DataStorage::Owned(data) => data.as_slice(),
            #[cfg(not(target_arch = "wasm32"))]
            DataStorage::Mapped(data) => data.as_ref(),
        }
    }

    fn from_file(path: impl AsRef<Path>) -> Result<DataStorage, QzdbError> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(DataStorage::Mapped(map_file(path)?))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let bytes = std::fs::read(path)?;
            Ok(DataStorage::Owned(Arc::new(bytes)))
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn map_file(path: impl AsRef<Path>) -> Result<Arc<Mmap>, QzdbError> {
    let file = File::open(path)?;
    // SAFETY: the mapping is read-only, the File is kept alive by the OS mapping,
    // and DataStorage owns the Mmap until every immutable snapshot is dropped.
    let mmap = unsafe { MmapOptions::new().map(&file)? };
    Ok(Arc::new(mmap))
}

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

/// 错误码（API_CONTRACT.md 错误码约定）。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    NotFound,
    Corrupted,
    OutOfBounds,
    InvalidParam,
    BadHeader,
    BadMagic,
    Unsupported,
    InvalidIp,
}

/// QZDB 操作错误。
#[derive(Debug, Clone)]
pub struct QzdbError {
    pub code: ErrorCode,
    pub message: String,
}

impl QzdbError {
    pub fn code(&self) -> ErrorCode {
        self.code
    }
}

impl std::fmt::Display for QzdbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for QzdbError {}

impl From<std::io::Error> for QzdbError {
    fn from(e: std::io::Error) -> Self {
        let code = if e.kind() == std::io::ErrorKind::NotFound {
            ErrorCode::NotFound
        } else {
            ErrorCode::Corrupted
        };
        QzdbError {
            code,
            message: e.to_string(),
        }
    }
}

fn err(code: ErrorCode, msg: impl Into<String>) -> QzdbError {
    QzdbError {
        code,
        message: msg.into(),
    }
}

/// 解析期边界守卫：把 `Option` 收口为 `QzdbError::OutOfBounds`，使畸形 .qzdb 文件
/// Fail-Closed（返回错误而非 panic 导致宿主进程崩溃）。
macro_rules! ro {
    ($opt:expr, $name:expr) => {
        $opt.ok_or_else(|| err(ErrorCode::OutOfBounds, $name))
    };
}

/// 安全单字节读取（越界返回 None，配合 `ro!` 收口）。
fn rget(d: &[u8], off: usize) -> Option<u8> {
    d.get(off).copied()
}

/// 把 `Vec<Option<T>>` 整体收口成 `Vec<T>`：任一元素缺失即返回 `Corrupted`，
/// 而不是 `unwrap()` panic。`collect::<Result<_,_>>()` 短路于首个错误。
fn take_all<T>(v: Vec<Option<T>>, name: &'static str) -> Result<Vec<T>, QzdbError> {
    v.into_iter()
        .map(|o| o.ok_or_else(|| err(ErrorCode::Corrupted, format!("{name} not initialized"))))
        .collect()
}

// ---------------------------------------------------------------------------
// CRC32
// ---------------------------------------------------------------------------

/// 规范 CRC32（与参考实现一致）：bytes[0..16] + 4 个零字节（代替 CRC 字段）+ bytes[20..]。
/// `crc32fast` 在 x86-64（PCLMULQDQ）/ aarch64（CRC 指令）上走硬件加速，
/// 多项式与初值/终值异或均为标准 CRC-32/IEEE，结果与旧版逐位一致。
fn compute_canonical_crc(data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(&data[..data.len().min(16)]);
    h.update(&[0u8; 4]);
    if let Some(rest) = data.get(20..) {
        h.update(rest);
    }
    h.finalize()
}

// ---------------------------------------------------------------------------
// 安全读取助手
// ---------------------------------------------------------------------------

/// 计算 GEO_ENTRIES 中单条条目的字节偏移。
///
/// 三个加数全部来自文件（`off_geo_entries` / `group_entry_offsets[g]` / `group_strides[g]`），
/// 畸形文件可让它们在 usize 上溢出。全程 saturating：溢出即饱和到 `usize::MAX`，
/// 后续 [`read_arr`] 的 `checked_add` 必然返回 `None`，降级为空值而非 panic。
#[inline(always)]
fn entry_off_of(
    off_geo_entries: u64,
    group_entry_offset: u64,
    entry_id: u32,
    stride: usize,
) -> usize {
    (off_geo_entries as usize)
        .saturating_add(group_entry_offset as usize)
        .saturating_add((entry_id as usize).saturating_mul(stride))
}

/// 定长读取的统一入口：`off + N` 用 `checked_add` 防止 usize 回绕
/// （回绕会让 `off + N > len` 判为 false 而后续切片 panic），
/// 越界一律返回 `None`。const 泛型使长度在编译期确定，零额外开销。
#[inline(always)]
fn read_arr<const N: usize>(d: &[u8], off: usize) -> Option<[u8; N]> {
    let end = off.checked_add(N)?;
    let slice = d.get(off..end)?;
    let mut out = [0u8; N];
    out.copy_from_slice(slice);
    Some(out)
}

#[inline(always)]
fn safe_read_u16(d: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(read_arr::<2>(d, off)?))
}

#[inline(always)]
fn safe_read_u24(d: &[u8], off: usize) -> Option<u32> {
    let b = read_arr::<3>(d, off)?;
    Some(b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16)
}

#[inline(always)]
fn safe_read_u32(d: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(read_arr::<4>(d, off)?))
}

#[inline(always)]
fn safe_read_u64(d: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(read_arr::<8>(d, off)?))
}

#[inline(always)]
fn safe_read_u48(d: &[u8], off: usize) -> Option<u64> {
    let b = read_arr::<6>(d, off)?;
    Some(
        b[0] as u64
            | (b[1] as u64) << 8
            | (b[2] as u64) << 16
            | (b[3] as u64) << 24
            | (b[4] as u64) << 32
            | (b[5] as u64) << 40,
    )
}

#[inline(always)]
fn safe_read_uint_width(d: &[u8], off: usize, width: usize) -> u32 {
    match width {
        1 => d.get(off).copied().map(u32::from).unwrap_or(0),
        2 => safe_read_u16(d, off).map(|v| v as u32).unwrap_or(0),
        3 => safe_read_u24(d, off).unwrap_or(0),
        4 => safe_read_u32(d, off).unwrap_or(0),
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// 版本档次判定契约（FORMAT §10.3 —— 8 种 SDK 逐字一致）
//
// 档次的权威来源是 Header.VersionMask（offset 6，u16 LE）与
// GROUP_SCHEMA.groupId，二者都是 one-hot 位掩码：
//   bit0=std(1) bit1=asn(2) bit2=pro(4) bit3=max(8) bit4=ult(16)
// 字段个数只是最后兜底。EDITION_BY_BIT 按 bit0..bit4 顺序给出档次名。
// ---------------------------------------------------------------------------

/// bit0..bit4 对应的档次名。
pub const EDITION_BY_BIT: [&str; 5] = ["std", "asn", "pro", "max", "ult"];

/// 各档次的规范字段表（仅在文件未自带 Metadata field_names 时使用）。
pub fn edition_field_names(edition: &str) -> Option<&'static [&'static str]> {
    match edition {
        "std" => Some(&[
            "continent",
            "country_code",
            "country",
            "province",
            "city",
            "isp",
        ]),
        "asn" => Some(&[
            "continent",
            "country_code",
            "country",
            "isp",
            "asn",
            "as_name",
            "as_domain",
            "usage_type",
        ]),
        "pro" => Some(&[
            "continent",
            "country_code",
            "country",
            "province",
            "city",
            "district",
            "geo_id",
            "longitude",
            "latitude",
            "timezone",
            "isp",
        ]),
        "max" => Some(&[
            "continent",
            "country_code",
            "country",
            "province",
            "city",
            "district",
            "geo_id",
            "longitude",
            "latitude",
            "timezone",
            "isp",
            "asn",
            "as_name",
            "as_domain",
            "usage_type",
        ]),
        "ult" => Some(&[
            "continent",
            "continent_en",
            "country_code",
            "country_alpha3",
            "country",
            "country_en",
            "province",
            "province_en",
            "city",
            "city_en",
            "district",
            "district_en",
            "geo_id",
            "longitude",
            "latitude",
            "timezone",
            "languages",
            "currency_code",
            "phone_prefix",
            "emoji_flag",
            "isp",
            "asn",
            "as_name",
            "as_domain",
            "usage_type",
        ]),
        _ => None,
    }
}

/// 档次来源：来自 VersionMask/groupId（权威）。
pub const EDITION_SOURCE_VERSION_MASK: &str = "version_mask";
/// 档次来源：来自 Metadata primary_version / 单条目 version_list。
pub const EDITION_SOURCE_METADATA: &str = "metadata";
/// 档次来源：兜底，字段数唯一匹配。
pub const EDITION_SOURCE_INFERRED: &str = "inferred";
/// 档次来源：确实判定不出，不臆造。
pub const EDITION_SOURCE_UNKNOWN: &str = "unknown";

/// 字段名来源：文件自带 Metadata field_names。
pub const FIELD_NAMES_SOURCE_METADATA: &str = "metadata";
/// 字段名来源：已知档次的规范表。
pub const FIELD_NAMES_SOURCE_EDITION: &str = "edition";
/// 字段名来源：field_0..field_N-1 占位符。
pub const FIELD_NAMES_SOURCE_SYNTHETIC: &str = "synthetic";

/// one-hot 掩码 → 档次名；非 one-hot 或越界返回 ""。
pub fn edition_from_mask(mask: u16) -> &'static str {
    if mask == 0 || (mask & (mask - 1)) != 0 {
        return "";
    }
    let bit = mask.trailing_zeros() as usize;
    if bit < EDITION_BY_BIT.len() {
        EDITION_BY_BIT[bit]
    } else {
        ""
    }
}

/// 字段数 → 档次名（仅当该基数在规范表中唯一时才成立）。
fn edition_by_field_count(count: usize) -> &'static str {
    let mut hit = "";
    for ed in EDITION_BY_BIT.iter() {
        if let Some(names) = edition_field_names(ed) {
            if names.len() == count {
                if !hit.is_empty() {
                    return ""; // 基数不唯一，不猜
                }
                hit = ed;
            }
        }
    }
    hit
}

/// field_0..field_{n-1} 占位符。
fn synthetic_field_names(count: usize) -> Vec<String> {
    (0..count).map(|i| format!("field_{}", i)).collect()
}

// ---------------------------------------------------------------------------
// 字段名归一化（转小写 + 去除 `_` 与 `-`，API_CONTRACT §6）
// ---------------------------------------------------------------------------

/// 由数值字段索引列表构建位掩码（索引 < 64 才置位；MAX_GEO_FIELDS=64 恒满足）。
fn build_numeric_mask(indices: &[usize]) -> u64 {
    indices
        .iter()
        .fold(0u64, |m, &i| if i < 64 { m | (1u64 << i) } else { m })
}

/// 栈缓冲版 normalize_key：语义与 normalize_key 逐字一致（跳过 '_'/'-'，
/// ASCII 小写，其余字符透传）。超长（>48 字节归一化结果）回退到 owned 分配。
fn norm_key_buf(name: &str) -> std::borrow::Cow<'_, str> {
    if !name
        .bytes()
        .any(|b| b == b'_' || b == b'-' || b.is_ascii_uppercase())
    {
        // 快路径：已是归一化形态，直接借用原串
        return std::borrow::Cow::Borrowed(name);
    }
    let mut buf = [0u8; 48];
    let mut n = 0usize;
    for &b in name.as_bytes() {
        if b == b'_' || b == b'-' {
            continue;
        }
        if n == buf.len() {
            return std::borrow::Cow::Owned(normalize_key(name));
        }
        buf[n] = b.to_ascii_lowercase();
        n += 1;
    }
    std::borrow::Cow::Owned(String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn normalize_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '_' || c == '-' {
            continue;
        }
        if c.is_ascii_alphabetic() {
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// 零分配字段名归一化比较：忽略 '_' / '-'，ASCII 字母小写化。
/// 用于 `field_index` 热路径，避免为 `country_code` 这类名字每次分配 String。
fn normalized_eq(a: &str, b: &str) -> bool {
    let mut bi = b.bytes().peekable();
    for ca in a.bytes() {
        if ca == b'_' || ca == b'-' {
            continue;
        }
        let cb = loop {
            match bi.peek() {
                Some(&c) if c == b'_' || c == b'-' => {
                    bi.next();
                }
                Some(&c) => break c,
                None => return false,
            }
        };
        bi.next();
        if ca.to_ascii_lowercase() != cb.to_ascii_lowercase() {
            return false;
        }
    }
    bi.all(|c| c == b'_' || c == b'-')
}

fn is_numeric_field_name(name: &str) -> bool {
    let mut key = [0u8; 9];
    let mut len = 0usize;
    for &byte in name.as_bytes() {
        if byte == b'_' || byte == b'-' {
            continue;
        }
        if len == key.len() {
            return false;
        }
        key[len] = byte.to_ascii_lowercase();
        len += 1;
    }
    matches!(&key[..len], b"geoid" | b"longitude" | b"latitude" | b"asn")
}

/// 检测 IPv4-Mapped IPv6 地址 (::ffff:a.b.c.d)。
#[inline(always)]
fn is_ipv4_mapped_v6(bytes: &[u8; 16]) -> bool {
    bytes[10] == 0xff && bytes[11] == 0xff && bytes[..10].iter().all(|&x| x == 0)
}

/// 原生浮点格式化（FORMAT §10.5 统一契约）——String 参照实现。
/// 生产路径全部走 fmt_native_float_buf 栈缓冲形态；本函数仅在缓冲
/// 装不下（{:.6}/{:.0} 大值浮点 >32B，合法数据不可达）时作为 build
/// 路径的回退被调用，见 build_geo_data 的 None 分支。
fn fmt_native_float(f: f64) -> String {
    if f.is_nan() || f.is_infinite() {
        return String::new();
    }
    if f == f.trunc() {
        if f.abs() < 9.223_372_036_854_776e18 {
            format!("{}", f as i64)
        } else {
            format!("{:.0}", f)
        }
    } else {
        format!("{:.6}", f)
    }
}

/// 零分配栈缓冲区原生浮点格式化。
fn fmt_native_float_buf(f: f64, buf: &mut [u8; 32]) -> Option<usize> {
    use std::io::Write;
    if f.is_nan() || f.is_infinite() {
        return Some(0);
    }
    let mut cursor = std::io::Cursor::new(&mut buf[..]);
    let result = if f == f.trunc() {
        if f.abs() < 9.223_372_036_854_776e18 {
            write!(cursor, "{}", f as i64)
        } else {
            write!(cursor, "{:.0}", f)
        }
    } else {
        write!(cursor, "{:.6}", f)
    };
    if result.is_ok() {
        Some(cursor.position() as usize)
    } else {
        None
    }
}

/// 零分配栈缓冲区无符号整数格式化。
#[inline(always)]
fn fmt_uint_buf(mut val: u32, buf: &mut [u8; 32]) -> usize {
    if val == 0 {
        buf[0] = b'0';
        return 1;
    }
    let mut temp = [0u8; 10];
    let mut i = 0;
    while val > 0 {
        temp[i] = b'0' + (val % 10) as u8;
        val /= 10;
        i += 1;
    }
    for j in 0..i {
        buf[j] = temp[i - 1 - j];
    }
    i
}

// ---------------------------------------------------------------------------
// 语义化用法类型（API_CONTRACT §6）
// ---------------------------------------------------------------------------

/// IP 使用场景类型。18 个已知场景 + 未知兜底。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageType {
    Known(KnownUsage),
    Unknown(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnownUsage {
    AiCrawler,
    Backbone,
    Broadband,
    Business,
    Cdn,
    Cloud,
    Dns,
    DataCenter,
    Education,
    Finance,
    Government,
    Iot,
    Mobile,
    Reserved,
    Satellite,
    Spider,
    Streaming,
    Vpn,
}

impl KnownUsage {
    pub fn raw(self) -> &'static str {
        match self {
            KnownUsage::AiCrawler => "AICrawler",
            KnownUsage::Backbone => "Backbone",
            KnownUsage::Broadband => "Broadband",
            KnownUsage::Business => "Business",
            KnownUsage::Cdn => "CDN",
            KnownUsage::Cloud => "Cloud",
            KnownUsage::Dns => "DNS",
            KnownUsage::DataCenter => "DataCenter",
            KnownUsage::Education => "Education",
            KnownUsage::Finance => "Finance",
            KnownUsage::Government => "Government",
            KnownUsage::Iot => "IoT",
            KnownUsage::Mobile => "Mobile",
            KnownUsage::Reserved => "Reserved",
            KnownUsage::Satellite => "Satellite",
            KnownUsage::Spider => "Spider",
            KnownUsage::Streaming => "Streaming",
            KnownUsage::Vpn => "VPN",
        }
    }

    pub fn display_zh(self) -> &'static str {
        match self {
            KnownUsage::AiCrawler => "AI 爬虫",
            KnownUsage::Backbone => "骨干网",
            KnownUsage::Broadband => "宽带",
            KnownUsage::Business => "企业",
            KnownUsage::Cdn => "CDN",
            KnownUsage::Cloud => "云服务",
            KnownUsage::Dns => "DNS",
            KnownUsage::DataCenter => "数据中心",
            KnownUsage::Education => "教育网",
            KnownUsage::Finance => "金融",
            KnownUsage::Government => "政府",
            KnownUsage::Iot => "物联网",
            KnownUsage::Mobile => "移动网络",
            KnownUsage::Reserved => "保留地址",
            KnownUsage::Satellite => "卫星互联网",
            KnownUsage::Spider => "爬虫",
            KnownUsage::Streaming => "流媒体",
            KnownUsage::Vpn => "VPN/代理",
        }
    }

    pub fn display_en(self) -> &'static str {
        match self {
            KnownUsage::AiCrawler => "AICrawler",
            KnownUsage::Backbone => "Backbone",
            KnownUsage::Broadband => "Broadband",
            KnownUsage::Business => "Business",
            KnownUsage::Cdn => "CDN",
            KnownUsage::Cloud => "Cloud",
            KnownUsage::Dns => "DNS",
            KnownUsage::DataCenter => "DataCenter",
            KnownUsage::Education => "Education",
            KnownUsage::Finance => "Finance",
            KnownUsage::Government => "Government",
            KnownUsage::Iot => "IoT",
            KnownUsage::Mobile => "Mobile",
            KnownUsage::Reserved => "Reserved",
            KnownUsage::Satellite => "Satellite",
            KnownUsage::Spider => "Spider",
            KnownUsage::Streaming => "Streaming",
            KnownUsage::Vpn => "VPN",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            KnownUsage::AiCrawler => "AI 训练 / AI 搜索爬虫（GPTBot、ClaudeBot 等）",
            KnownUsage::Backbone => "运营商骨干传输网 / 国际出口",
            KnownUsage::Broadband => "家庭/企业宽带接入（xDSL、光纤、Cable、拨号等）",
            KnownUsage::Business => "企业专线 / 企业组网",
            KnownUsage::Cdn => "内容分发网络",
            KnownUsage::Cloud => "公有云 / 托管云（AWS、阿里云、Azure 等）",
            KnownUsage::Dns => "DNS 基础设施 / Anycast DNS",
            KnownUsage::DataCenter => "IDC / 机房托管",
            KnownUsage::Education => "高校 / 科研网（CERNET 等）",
            KnownUsage::Finance => "银行 / 证券 / 保险等金融机构",
            KnownUsage::Government => "政务 / 公共机构网络",
            KnownUsage::Iot => "物联网设备接入网络",
            KnownUsage::Mobile => "蜂窝移动网络（2G/3G/4G/5G）",
            KnownUsage::Reserved => "保留 / 未分配地址",
            KnownUsage::Satellite => "卫星 / 低轨星座接入（Starlink 等）",
            KnownUsage::Spider => "通用搜索引擎 / 通用网络爬虫",
            KnownUsage::Streaming => "音视频 / 直播流媒体平台",
            KnownUsage::Vpn => "VPN / 代理 / 隐私网络出口",
        }
    }
}

impl UsageType {
    pub fn from_raw(raw: &str) -> UsageType {
        let r = raw.trim();
        let k = match r.to_ascii_lowercase().as_str() {
            "aicrawler" => KnownUsage::AiCrawler,
            "backbone" => KnownUsage::Backbone,
            "broadband" => KnownUsage::Broadband,
            "business" => KnownUsage::Business,
            "cdn" => KnownUsage::Cdn,
            "cloud" => KnownUsage::Cloud,
            "dns" => KnownUsage::Dns,
            "datacenter" => KnownUsage::DataCenter,
            "education" => KnownUsage::Education,
            "finance" => KnownUsage::Finance,
            "government" => KnownUsage::Government,
            "iot" => KnownUsage::Iot,
            "mobile" => KnownUsage::Mobile,
            "reserved" => KnownUsage::Reserved,
            "satellite" => KnownUsage::Satellite,
            "spider" => KnownUsage::Spider,
            "streaming" => KnownUsage::Streaming,
            "vpn" => KnownUsage::Vpn,
            _ => {
                if r.is_empty() || r.eq_ignore_ascii_case("unknown") {
                    return UsageType::Unknown(String::new());
                }
                return UsageType::Unknown(r.to_string());
            }
        };
        UsageType::Known(k)
    }

    pub fn raw_value(&self) -> &str {
        match self {
            UsageType::Known(k) => k.raw(),
            UsageType::Unknown(s) => s.as_str(),
        }
    }

    pub fn is_known(&self) -> bool {
        matches!(self, UsageType::Known(_))
    }

    pub fn display_zh(&self) -> &str {
        match self {
            UsageType::Known(k) => k.display_zh(),
            UsageType::Unknown(s) => if s.is_empty() { "" } else { "未知" },
        }
    }

    pub fn display_en(&self) -> &str {
        match self {
            UsageType::Known(k) => k.display_en(),
            UsageType::Unknown(s) => if s.is_empty() { "" } else { "Unknown" },
        }
    }

    pub fn description(&self) -> &str {
        match self {
            UsageType::Known(k) => k.description(),
            UsageType::Unknown(_) => "",
        }
    }
}

// ---------------------------------------------------------------------------
// GeoInfo 响应实体
// ---------------------------------------------------------------------------

/// `GeoData` 的不可变数据体：全部字段在构造期定死，此后只读。
/// 单条记录整体挂在一个 `Arc` 下——`GeoInfo: Clone` 退化为一次原子引用计数
/// 递增，不再逐字段逐计数器克隆（跨语言对拍中 owned `find_uint` 慢于
/// Go/C#/C 的直接原因：其他语言 GeoInfo 本就是引用语义，克隆即指针复制）。
///
/// 值表示：
/// - 池字符串持有快照池内去重后的 `Arc<str>`（无 `Box::leak`，随快照与响应释放自动回收）；
/// - 内联值同 `GeoInfoRef`：数字/浮点在 32 字节栈缓冲内格式化，零分配；
/// - `to_pipe` 惰性化：首次 `to_pipe` 才拼接（缓存 blob 专属 OnceLock），
///   常规 find_uint 契约路径不再为每个构造 spend pipe 预算。
///
/// `GeoData` 从不暴露 `&mut`。
/// 不可变字段模式元信息：由 `Arc` 在快照、`GeoInfo`、`GeoInfoRef`、投影与合并结果间共享，
/// 随引用归零自动回收，避免 `Box::leak` 在热更新或 `ChainedReader` Merge 查询中持续泄漏。
#[derive(Debug)]
struct GeoSchema {
    field_names: Box<[String]>,
    norm_map: HashMap<String, usize>,
    numeric_indices: Box<[usize]>,
    numeric_mask: u64,
}

impl GeoSchema {
    fn new(field_names: Vec<String>) -> Arc<Self> {
        let mut norm_map = HashMap::with_capacity(field_names.len());
        let mut numeric_indices = Vec::new();
        for (i, n) in field_names.iter().enumerate() {
            norm_map.entry(normalize_key(n)).or_insert(i);
            if is_numeric_field_name(n) {
                numeric_indices.push(i);
            }
        }
        let numeric_mask = build_numeric_mask(&numeric_indices);
        Arc::new(GeoSchema {
            field_names: field_names.into_boxed_slice(),
            norm_map,
            numeric_indices: numeric_indices.into_boxed_slice(),
            numeric_mask,
        })
    }
}

#[derive(Debug)]
struct GeoData {
    schema: Arc<GeoSchema>,
    values: Box<[FieldVal<'static>]>,
    /// 惰性 to_pipe 缓存。blob 未跨线程共享时只有本线程 RMW；
    /// 用户手工把 `Arc<GeoInfo>` 移交他核时，OnceLock 的原子保证安全（能接受）。
    pipe: OnceLock<Arc<str>>,
    /// FORMAT §10.5：含超 32B 原生浮点堆回退值时为 false，零拷贝视图须拒绝。
    ref_safe: bool,
}

impl GeoData {
    #[inline]
    fn build_pipe_text(values: &[FieldVal<'static>]) -> Arc<str> {
        let mut pipe = String::with_capacity(values.iter().map(|v| v.as_str().len() + 1).sum());
        for (i, v) in values.iter().enumerate() {
            if i > 0 {
                pipe.push('|');
            }
            pipe.push_str(v.as_str());
        }
        Arc::from(pipe)
    }
}

/// 单条 IP 的地理信息响应（API_CONTRACT §6）。
///
/// 拥有所有权的实体，但内部为 `Arc<GeoData>` 单引用计数：`Clone` 为一次
/// 原子递增。字段改为访问器：`values()` / `field_names()`（等价旧的
/// pub 字段视图）。线程本地解码缓存下，命中路径 = 本核私有 Arc 计数
/// +1/-1，零堆分配、零跨核共享写。
pub struct GeoInfo {
    inner: Arc<GeoData>,
}

impl GeoInfo {
    /// 两个句柄是否指向同一份解码数据（缓存命中 / 批内 rowId 复用判定）。
    #[inline]
    pub fn ptr_eq(&self, other: &GeoInfo) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl Clone for GeoInfo {
    #[inline]
    fn clone(&self) -> Self {
        GeoInfo { inner: Arc::clone(&self.inner) }
    }
}

impl std::fmt::Debug for GeoInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 与旧 derive(Debug) 输出形态保持一致（字段名 + 值平面展开）
        f.debug_struct("GeoInfo")
            .field("field_names", &self.inner.schema.field_names)
            .field("values", &self.inner.values)
            .finish()
    }
}

impl GeoInfo {
    /// 字段名列表（等价旧 `pub field_names` 字段视图）。
    #[inline]
    pub fn field_names(&self) -> &[String] {
        &self.inner.schema.field_names
    }

    /// 字段值列表（等价旧 `pub values` 字段视图）。
    /// 元素借用或内联，按 `Deref<str>`/`as_str()` 读取字符串。
    #[inline]
    pub fn values(&self) -> &[FieldVal<'static>] {
        &self.inner.values
    }

    /// 数值字段索引（to_json 数字化契约的判定来源）。
    #[inline]
    pub fn numeric_indices(&self) -> &[usize] {
        &self.inner.schema.numeric_indices
    }

    /// to_json 数字化位掩码。等价 `build_numeric_mask(self.numeric_indices())`。
    #[inline]
    pub fn numeric_mask(&self) -> u64 {
        self.inner.schema.numeric_mask
    }

    /// 按字段名取值（大小写/下划线/连字符不敏感）。未匹配返回 ""，绝不 panic。
    ///
    /// 归一化优先在 48 字节栈缓冲完成（与 `GeoInfoRef::get` 同构），
    /// 超长时回退到 owned 分配；常见字段名命中零堆分配。
    pub fn get(&self, name: &str) -> &str {
        let key = norm_key_buf(name);
        self.inner
            .schema
            .norm_map
            .get(key.as_ref())
            .and_then(|i| self.inner.values.get(*i))
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    /// 全部字段以 `|` 拼接（直接拼接已解码字符串，禁止重新格式化浮点）。
    /// pipe 惰性编码：首次调用拼接并缓存进 blob 专属 OnceLock，
    /// 之后每次调用仅一次 String 克隆（返回值语义与签名不变）。
    pub fn to_pipe(&self) -> String {
        self.inner
            .pipe
            .get_or_init(|| GeoData::build_pipe_text(&self.inner.values))
            .to_string()
    }

    /// 字段名 → 值（全 string）。
    pub fn to_map(&self) -> HashMap<String, String> {
        let mut m = HashMap::with_capacity(self.inner.schema.field_names.len());
        for (i, name) in self.inner.schema.field_names.iter().enumerate() {
            let v = self
                .inner
                .values
                .get(i)
                .map(|s| s.as_str().to_string())
                .unwrap_or_default();
            m.insert(name.clone(), v);
        }
        m
    }

    /// 手写 JSON 序列化（API_CONTRACT §6）：longitude/latitude/asn/geo_id 输出为数字，
    /// 空值 → 数值字段 `null`、其余 `""`；无法解析为数字 → `null`。
    pub fn to_json(&self) -> String {
        let mut out = String::from("{");
        let mut first = true;
        for (i, name) in self.inner.schema.field_names.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            let val = self.inner.values.get(i).map(|s| s.as_str()).unwrap_or("");
            if !first {
                out.push(',');
            }
            first = false;
            out.push('"');
            out.push_str(&escape_json(name));
            out.push_str("\":");
            let numeric = i < 64 && (self.inner.schema.numeric_mask >> i) & 1 != 0;
            if val.is_empty() {
                out.push_str(if numeric { "null" } else { "\"\"" });
            } else if numeric {
                if is_json_number(val) {
                    out.push_str(val);
                } else {
                    out.push_str("null");
                }
            } else {
                out.push('"');
                out.push_str(&escape_json(val));
                out.push('"');
            }
        }
        out.push('}');
        out
    }

    pub fn to_string_pipe(&self) -> String {
        self.to_pipe()
    }

    // ---- 语义化 Getter 全集（缺失返回 "" 或 None） ----

    pub fn country(&self) -> &str {
        self.get("country")
    }
    pub fn country_en(&self) -> &str {
        self.get("country_en")
    }
    pub fn province(&self) -> &str {
        self.get("province")
    }
    pub fn province_en(&self) -> &str {
        self.get("province_en")
    }
    pub fn city(&self) -> &str {
        self.get("city")
    }
    pub fn city_en(&self) -> &str {
        self.get("city_en")
    }
    pub fn district(&self) -> &str {
        self.get("district")
    }

    pub fn geo_id(&self) -> Option<u64> {
        let v = self.get("geo_id");
        if v.is_empty() {
            None
        } else {
            v.parse::<u64>().ok()
        }
    }

    pub fn longitude(&self) -> Option<f64> {
        let v = self.get("longitude");
        if v.is_empty() {
            None
        } else {
            v.parse::<f64>().ok()
        }
    }

    pub fn latitude(&self) -> Option<f64> {
        let v = self.get("latitude");
        if v.is_empty() {
            None
        } else {
            v.parse::<f64>().ok()
        }
    }

    pub fn timezone(&self) -> &str {
        self.get("timezone")
    }
    pub fn isp(&self) -> &str {
        self.get("isp")
    }
    pub fn isp_en(&self) -> &str {
        self.get("isp_en")
    }

    pub fn asn(&self) -> Option<u64> {
        let v = self.get("asn");
        if v.is_empty() {
            None
        } else {
            v.parse::<u64>().ok()
        }
    }

    pub fn as_name(&self) -> &str {
        self.get("as_name")
    }
    pub fn as_domain(&self) -> &str {
        self.get("as_domain")
    }

    pub fn usage_type(&self) -> UsageType {
        UsageType::from_raw(self.get("usage_type"))
    }

    // 数据集以 country_code 存储 ISO 3166-1 alpha-2（如 "CN"），并不存在 country_alpha2 字段；
    // country_alpha2 重定向到 country_code 以返回真实二字码（历史返回 "" 为字段名笔误 bug）。
    pub fn country_alpha2(&self) -> &str {
        self.get("country_code")
    }
    pub fn country_alpha3(&self) -> &str {
        self.get("country_alpha3")
    }
    pub fn currency_code(&self) -> &str {
        self.get("currency_code")
    }
    pub fn currency_name(&self) -> &str {
        self.get("currency_name")
    }
    pub fn phone_prefix(&self) -> &str {
        self.get("phone_prefix")
    }
    pub fn emoji_flag(&self) -> &str {
        self.get("emoji_flag")
    }
    pub fn languages(&self) -> &str {
        self.get("languages")
    }
    pub fn continent(&self) -> &str {
        self.get("continent")
    }
    pub fn continent_en(&self) -> &str {
        self.get("continent_en")
    }
    pub fn country_code(&self) -> &str {
        self.get("country_code")
    }

    /// `getCidr()` 恒返回 ""（CIDR 非数据库字段）。真实网段用 `reader.lookup_cidr(ip)`。
    pub fn get_cidr(&self) -> &str {
        self.get("cidr")
    }
}

impl std::fmt::Display for GeoInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_pipe())
    }
}

impl PartialEq for GeoInfo {
    fn eq(&self, other: &Self) -> bool {
        self.inner.schema.field_names == other.inner.schema.field_names
            && self.inner.values.len() == other.inner.values.len()
            && self
                .inner
                .values
                .iter()
                .zip(other.inner.values.iter())
                .all(|(a, b)| a.as_str() == b.as_str())
    }
}

impl Eq for GeoInfo {}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn is_json_number(v: &str) -> bool {
    let bytes = v.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut pos = 0usize;
    if bytes[pos] == b'-' {
        pos += 1;
        if pos == bytes.len() {
            return false;
        }
    }
    match bytes[pos] {
        b'0' => pos += 1,
        b'1'..=b'9' => {
            pos += 1;
            while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
                pos += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == start {
            return false;
        }
    }
    if matches!(bytes.get(pos), Some(b'e' | b'E')) {
        pos += 1;
        if matches!(bytes.get(pos), Some(b'+' | b'-')) {
            pos += 1;
        }
        let start = pos;
        while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == start {
            return false;
        }
    }
    pos == bytes.len()
}

// ---------------------------------------------------------------------------
// GeoInfoRef 零拷贝借用响应实体
// ---------------------------------------------------------------------------

const MAX_GEO_FIELDS: usize = 64;

/// 字段值借用、内联栈存储或快照池 Arc<str> 引用。
#[derive(Clone, Debug)]
pub enum FieldVal<'a> {
    Borrowed(&'a str),
    Inline(InlineBuf),
    Arc(Arc<str>),
}

/// 栈内联小字符串（≤32 字节的 ASCII 快路径，如格式化后的经纬度/整数）。
///
/// 字段私有 + 构造器私有：只有 `fmt_native_float_buf` / `fmt_uint_buf`
///（只输出 ASCII 数字 / `.` / `-`）能构造 `InlineBuf`，因此 `as_str` 中
/// `from_utf8_unchecked` 的不变量恒成立。公开枚举此前允许外部安全代码
/// 构造任意 `(buf, len)` 再调安全方法 `as_str()`（旧 unchecked 实现下触发 UB；
/// 现实现已改用 checked 转换，此处再以类型系统彻底封堵非法构造，并恢复
/// unchecked 快路径）。
#[derive(Clone, Copy, Debug)]
pub struct InlineBuf {
    buf: [u8; 32],
    len: u8,
}

impl InlineBuf {
    fn new(buf: [u8; 32], len: u8) -> Self {
        assert!((len as usize) <= buf.len(), "InlineBuf len out of bounds");
        InlineBuf { buf, len }
    }

    #[inline(always)]
    fn as_str(&self) -> &str {
        let len = (self.len as usize).min(self.buf.len());
        // SAFETY: 仅由 fmt_native_float_buf / fmt_uint_buf 构造，只写入 ASCII；
        // 字段与构造器均私有，且 len 已钳制在 buf.len() 以内。
        unsafe { std::str::from_utf8_unchecked(&self.buf[..len]) }
    }
}

impl<'a> FieldVal<'a> {
    pub const EMPTY: Self = FieldVal::Borrowed("");

    #[inline]
    pub fn as_str(&self) -> &str {
        match self {
            FieldVal::Borrowed(s) => s,
            FieldVal::Inline(inline) => inline.as_str(),
            FieldVal::Arc(s) => s.as_ref(),
        }
    }
}

impl<'a> std::ops::Deref for FieldVal<'a> {
    type Target = str;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl<'a, 'b> PartialEq<FieldVal<'b>> for FieldVal<'a> {
    #[inline]
    fn eq(&self, other: &FieldVal<'b>) -> bool {
        self.as_str() == other.as_str()
    }
}

impl<'a> Eq for FieldVal<'a> {}

impl<'a> PartialEq<str> for FieldVal<'a> {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl<'a> PartialEq<&str> for FieldVal<'a> {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl<'a> AsRef<str> for FieldVal<'a> {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// 单条 IP 的地理信息响应借用视图（零拷贝，API_CONTRACT §6）。
///
/// 底层直接复用线程本地解码缓存中的 `Arc<GeoData>`（仅 8 字节句柄，消除旧版
/// 2.6 KB 栈数组初始化与拷贝开销），`to_geo_info()` 退化为 O(1) `Arc::clone`。
#[derive(Clone)]
pub struct GeoInfoRef<'a> {
    pub(crate) inner: Arc<GeoData>,
    #[allow(dead_code)]
    pub(crate) _anchor: std::marker::PhantomData<&'a ()>,
}

impl<'a> std::fmt::Debug for GeoInfoRef<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut d = f.debug_struct("GeoInfoRef");
        for (i, name) in self.field_names().iter().enumerate() {
            d.field(name, &self.get_value_at(i));
        }
        d.finish()
    }
}

impl<'a> GeoInfoRef<'a> {
    /// 按字段名取值（大小写/下划线/连字符不敏感）。未匹配返回 ""，绝不 panic。
    ///
    /// 归一化优先在 48 字节栈缓冲完成，超长时回退到 owned 分配。
    #[inline]
    pub fn get(&self, name: &str) -> &str {
        let key = norm_key_buf(name);
        self.inner
            .schema
            .norm_map
            .get(key.as_ref())
            .and_then(|&i| self.inner.values.get(i))
            .map(|v| v.as_str())
            .unwrap_or("")
    }

    /// 获取指定索引处的字段值。
    #[inline]
    pub fn get_value_at(&self, idx: usize) -> &str {
        self.inner.values.get(idx).map(|v| v.as_str()).unwrap_or("")
    }

    /// 字段数量。
    #[inline]
    pub fn len(&self) -> usize {
        self.inner.values.len()
    }

    /// 是否为空。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inner.values.is_empty()
    }

    /// 字段名列表切片。
    #[inline]
    pub fn field_names(&self) -> &[String] {
        let max_len = self.inner.values.len().min(self.inner.schema.field_names.len());
        &self.inner.schema.field_names[..max_len]
    }

    /// 全部字段以 `|` 拼接（直接拼接已解码字符串，禁止重新格式化浮点）。
    pub fn to_pipe(&self) -> String {
        self.inner
            .pipe
            .get_or_init(|| GeoData::build_pipe_text(&self.inner.values))
            .to_string()
    }

    /// `to_pipe()` 的别名。
    pub fn to_string_pipe(&self) -> String {
        self.to_pipe()
    }

    /// 字段名 → 值（全 String）。
    pub fn to_map(&self) -> HashMap<String, String> {
        let mut m = HashMap::with_capacity(self.len());
        for (i, name) in self.field_names().iter().enumerate() {
            let v = self.get_value_at(i).to_string();
            m.insert(name.clone(), v);
        }
        m
    }

    /// 手写 JSON 序列化（API_CONTRACT §6）：longitude/latitude/asn/geo_id 输出为数字，
    /// 空值 → 数值字段 `null`、其余 `""`；无法解析为数字 → `null`。
    pub fn to_json(&self) -> String {
        let mut out = String::from("{");
        let mut first = true;
        let names = self.field_names();
        let mask = self.inner.schema.numeric_mask;
        for (i, name) in names.iter().enumerate() {
            if name.is_empty() {
                continue;
            }
            let val = self.get_value_at(i);
            if !first {
                out.push(',');
            }
            first = false;
            out.push('"');
            out.push_str(&escape_json(name));
            out.push_str("\":");
            let numeric = i < 64 && (mask >> i) & 1 != 0;
            if val.is_empty() {
                out.push_str(if numeric { "null" } else { "\"\"" });
            } else if numeric {
                if is_json_number(val) {
                    out.push_str(val);
                } else {
                    out.push_str("null");
                }
            } else {
                out.push('"');
                out.push_str(&escape_json(val));
                out.push('"');
            }
        }
        out.push('}');
        out
    }

    /// 转换为拥有所有权的 `GeoInfo` 实体（O(1) `Arc::clone`，零堆分配）。
    #[inline]
    pub fn to_geo_info(&self) -> GeoInfo {
        GeoInfo {
            inner: Arc::clone(&self.inner),
        }
    }

    // ---- 语义化 Getter 全集（缺失返回 "" 或 None） ----

    pub fn country(&self) -> &str {
        self.get("country")
    }
    pub fn country_en(&self) -> &str {
        self.get("country_en")
    }
    pub fn province(&self) -> &str {
        self.get("province")
    }
    pub fn province_en(&self) -> &str {
        self.get("province_en")
    }
    pub fn city(&self) -> &str {
        self.get("city")
    }
    pub fn city_en(&self) -> &str {
        self.get("city_en")
    }
    pub fn district(&self) -> &str {
        self.get("district")
    }

    pub fn geo_id(&self) -> Option<u64> {
        let v = self.get("geo_id");
        if v.is_empty() {
            None
        } else {
            v.parse::<u64>().ok()
        }
    }

    pub fn longitude(&self) -> Option<f64> {
        let v = self.get("longitude");
        if v.is_empty() {
            None
        } else {
            v.parse::<f64>().ok()
        }
    }

    pub fn latitude(&self) -> Option<f64> {
        let v = self.get("latitude");
        if v.is_empty() {
            None
        } else {
            v.parse::<f64>().ok()
        }
    }

    pub fn timezone(&self) -> &str {
        self.get("timezone")
    }
    pub fn isp(&self) -> &str {
        self.get("isp")
    }
    pub fn isp_en(&self) -> &str {
        self.get("isp_en")
    }

    pub fn asn(&self) -> Option<u64> {
        let v = self.get("asn");
        if v.is_empty() {
            None
        } else {
            v.parse::<u64>().ok()
        }
    }

    pub fn as_name(&self) -> &str {
        self.get("as_name")
    }
    pub fn as_domain(&self) -> &str {
        self.get("as_domain")
    }

    pub fn usage_type(&self) -> UsageType {
        UsageType::from_raw(self.get("usage_type"))
    }

    pub fn country_alpha2(&self) -> &str {
        self.get("country_code")
    }
    pub fn country_alpha3(&self) -> &str {
        self.get("country_alpha3")
    }
    pub fn currency_code(&self) -> &str {
        self.get("currency_code")
    }
    pub fn currency_name(&self) -> &str {
        self.get("currency_name")
    }
    pub fn phone_prefix(&self) -> &str {
        self.get("phone_prefix")
    }
    pub fn emoji_flag(&self) -> &str {
        self.get("emoji_flag")
    }
    pub fn languages(&self) -> &str {
        self.get("languages")
    }
    pub fn continent(&self) -> &str {
        self.get("continent")
    }
    pub fn continent_en(&self) -> &str {
        self.get("continent_en")
    }
    pub fn country_code(&self) -> &str {
        self.get("country_code")
    }
    pub fn get_cidr(&self) -> &str {
        self.get("cidr")
    }
}

impl<'a> std::fmt::Display for GeoInfoRef<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_pipe())
    }
}

impl<'a> From<GeoInfoRef<'a>> for GeoInfo {
    fn from(r: GeoInfoRef<'a>) -> Self {
        r.to_geo_info()
    }
}

impl<'a> From<&'a GeoInfoRef<'a>> for GeoInfo {
    fn from(r: &'a GeoInfoRef<'a>) -> Self {
        r.to_geo_info()
    }
}

impl<'a, 'b> PartialEq<GeoInfoRef<'b>> for GeoInfoRef<'a> {
    fn eq(&self, other: &GeoInfoRef<'b>) -> bool {
        self.field_names() == other.field_names()
            && self.len() == other.len()
            && (0..self.len()).all(|i| self.get_value_at(i) == other.get_value_at(i))
    }
}

impl<'a> Eq for GeoInfoRef<'a> {}

impl<'a> PartialEq<GeoInfo> for GeoInfoRef<'a> {
    fn eq(&self, other: &GeoInfo) -> bool {
        self.field_names() == other.field_names()
            && self.len() == other.values().len()
            && (0..self.len()).all(|i| {
                self.get_value_at(i) == other.values().get(i).map(|s| s.as_ref()).unwrap_or("")
            })
    }
}

impl<'a> PartialEq<GeoInfoRef<'a>> for GeoInfo {
    fn eq(&self, other: &GeoInfoRef<'a>) -> bool {
        other == self
    }
}

// ---------------------------------------------------------------------------
// 行号三元组 / 批量结果
// ---------------------------------------------------------------------------

/// 行号三元组（geo_id, asn_id, usage_id）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowIds {
    pub geo_id: u32,
    pub asn_id: u32,
    pub usage_id: u32,
}

/// 批量查询结果：三态（命中 / 未命中 / 错误）。
#[derive(Debug, Clone)]
pub struct BatchResult {
    pub ip: String,
    pub geo_info: Option<GeoInfo>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// 不可变快照（加载期构建一次，查询期只读）
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// 线程本地 GeoInfo 解码缓存
// ---------------------------------------------------------------------------
//
// 取代旧的「per-snapshot 共享 fill-once 缓存」（ArcSwapOption<CacheNode>）。
// 旧缓存虽然命中无锁，但返回的 Arc 单元是**全体线程共享**的：owned 查询每次
// 命中都 +1/-1 引用计数，16 核在同一条缓存行上乒乓（16T 反比 1T 还慢）。
//
// 新模型：每个线程持有独立 4 路组相联表；同一 entry 在本线程首次查询时**私有解码**
// （Arc<GeoData> 只由本线程创建），之后命中共享的只有那条不可变的数据本身，
// 引用计数变化只发生在本核 L1 的私有缓存行上——查询路径对共享状态零写入，
// 与 contains_* 一样随核数线性扩展。
//
// 代价（可接受）：跨线程重复解码一次（每线程每 entry 一次，~百 ns 级、
// 随后归零）；线程直映射表上限 1<<14 槽，超出部分每次重算——与旧差分只在
// 「重复解码发生在本线程」。
//
// 键 = (快照 generation, entry_id)：generation 随快照创建单调递增，reload 后旧代项永不命中，
// 无需任何失效扫描（也不可能命中新快照上的旧数据）。空快照占位也有独立 generation。

struct LocalGeoSlot {
    generation: u64,
    entry: u32,
    val: Arc<GeoInfo>,
}

/// 一行的 4 个槽位连续存放（组相联探测与替换都在行内完成）。
struct LocalGeoLine {
    slots: [Option<LocalGeoSlot>; LOCAL_GEO_WAYS],
}

struct LocalGeoTable {
    /// 行体按需懒分配：基础表只有 LINES 个指针（16K × 8B ≈ 128KB/线程，
    /// wasm 8KB），触及的行才分配 128B 行体——内存 ∝ 实际工作集而非线程数：
    /// 热点负载（少量 entry 高频复用）每线程仅几 KB，64 线程全热点不再
    /// 放大到 ~128MB；随机全表负载上限 ≈ 128KB + LINES×128B ≈ 2.2MB，
    /// 与旧整表预分配 ~2MB 同量级。行索引掩码不变，命中行为与旧版一致。
    lines: Box<[Option<Box<LocalGeoLine>>]>, // len = LOCAL_GEO_LINES
    /// 轮转替换游标：miss 替换 victim 起步路（随机负载下等价随机替换，足够）。
    rot: u32,
}

thread_local! {
    static LOCAL_GEO: RefCell<LocalGeoTable> = {
        RefCell::new(LocalGeoTable {
            lines: (0..LOCAL_GEO_LINES).map(|_| None).collect::<Vec<_>>().into_boxed_slice(),
            rot: 0,
        })
    };
}

/// entry_id → 组行号：64 位乘法散列（splitmix 常数）打散 entry 序列的
/// 结构性低位模式（顺序 id、/rand 间隔等），让热池条目在组内均匀分布。
#[inline]
fn local_geo_line(entry: u32) -> usize {
    let x = (entry as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (x >> 32) as usize & (LOCAL_GEO_LINES - 1)
}

/// 慢速取线程本地解码记录：命中克隆（计数只在本核动），未命中私有解码后入表。
///
/// 返回 `Arc<GeoInfo>`：owned 查询取 `GeoInfo::clone(&a)`（内层单计数递增），
/// `find_shared` 直接返回 Arc 克隆——两条路径都零堆分配、零跨核原子 RMW。
///
/// 4 路组相联：先探完本组 4 路再谈 miss；miss 装载时优先替换无关代次（generation
/// 不匹配，reload 后的死数据）或空槽，否则按轮转游标替换。
#[inline]
fn geo_local_lookup(
    generation: u64,
    entry: u32,
    build: impl FnOnce() -> Option<Arc<GeoInfo>>,
) -> Option<Arc<GeoInfo>> {
    let li = local_geo_line(entry);
    LOCAL_GEO.with_borrow_mut(|t| {
        if let Some(line) = &t.lines[li] {
            for slot in line.slots.iter().flatten() {
                if slot.generation == generation && slot.entry == entry {
                    return Some(Arc::clone(&slot.val));
                }
            }
        }
        let built = build()?;
        let rot = (t.rot & (LOCAL_GEO_WAYS as u32 - 1)) as usize;
        t.rot = t.rot.wrapping_add(1);
        let line = t.lines[li].get_or_insert_with(|| {
            Box::new(LocalGeoLine {
                slots: std::array::from_fn(|_| None),
            })
        });
        let mut victim = rot;
        for w in 0..LOCAL_GEO_WAYS {
            if line.slots[w]
                .as_ref()
                .is_none_or(|s| s.generation != generation)
            {
                victim = w;
                break;
            }
        }
        line.slots[victim] = Some(LocalGeoSlot {
            generation,
            entry,
            val: Arc::clone(&built),
        });
        Some(built)
    })
}

pub struct SnapshotInner {
    data: DataStorage,
    group_index: usize,

    // 头部解析结果
    _flags: u16,
    has_v4: bool,
    has_v6: bool,
    v4_node_24: bool,
    v6_node_24: bool,
    v6_jump_bits: usize,
    pool_count: usize,
    _pool_idx_size: usize,
    _geo_count: usize,
    row_count: usize,
    v4_node_count: u32,
    v6_node_count: u32,
    ip_row_size: usize,

    row_geo_width: usize,
    row_asn_width: usize,
    row_usage_width: usize,
    row_geo_offset: usize,
    row_asn_offset: usize,
    row_usage_offset: usize,

    off_v4_jump: u64,
    off_v4_nodes: u64,
    off_v6_jump: u64,
    off_v6_nodes: u64,
    off_ip_row: u64,
    off_geo_entries: u64,
    _off_pools: u64,
    _off_meta: u64,
    off_row_schema: u64,
    _off_group_schema: u64,

    group_field_counts: Vec<usize>,
    group_entry_counts: Vec<u32>,
    group_dim_masks: Vec<u16>,
    group_entry_offsets: Vec<u64>,
    group_strides: Vec<usize>,
    group_field_widths: Vec<Vec<usize>>,
    group_field_offsets: Vec<Vec<usize>>,
    group_field_native: Vec<Vec<bool>>,
    group_field_native_type: Vec<Vec<usize>>,

    /// 字符串池：快照生命期 Arc<str> 引用，快照与响应释放时自动回收，零全局泄漏。
    pools: Vec<Vec<Vec<Arc<str>>>>,

    // 模式元信息（Arc 共享，随快照与 GeoInfo 引用归零自动释放，零 Box::leak）
    schema: Arc<GeoSchema>,
    version: String,
    description: String,
    data_month: String,
    build_time: String,
    scope: String, // Metadata TLV type=6（v2.4 权威；无条目 ""）
    edition: String,
    version_mask: u16,
    edition_source: &'static str,
    field_names_source: &'static str,
    canonical_crc: OnceLock<u32>,
    entry_flags: OnceLock<Box<[u32]>>,

    // 快照代次：线程本地解码缓存的键前段（进程内单调递增，见 next_geo_gen）。
    generation: u64,
}

impl std::fmt::Debug for SnapshotInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotInner")
            .field("version", &self.version)
            .field("edition", &self.edition)
            .field("row_count", &self.row_count)
            .finish()
    }
}

impl SnapshotInner {
    fn from_bytes(
        data: DataStorage,
        group_index: usize,
        verify_crc: bool,
    ) -> Result<SnapshotInner, QzdbError> {
        let d = data.as_slice();
        let data_len = d.len() as u64;

        if data_len < 4 {
            return Err(err(ErrorCode::Corrupted, "file too small (<4 bytes)"));
        }

        if &d[..4] != b"QZDB" {
            return Err(err(ErrorCode::BadMagic, "invalid magic"));
        }

        if data_len < 192 {
            return Err(err(ErrorCode::Corrupted, "file too small (<192 bytes)"));
        }

        let fmt_ver = d[4];
        if fmt_ver != 1 {
            return Err(err(
                ErrorCode::Unsupported,
                format!("unsupported version: {} (only v1 supported)", fmt_ver),
            ));
        }

        // VersionMask（offset 6）是档次判定的权威来源，必须在 flags 之前读出。
        let version_mask = safe_read_u16(d, 6).unwrap();

        let flags = safe_read_u16(d, 8).unwrap();
        let has_v4 = flags & 1 != 0;
        let has_v6 = flags & 2 != 0;
        let v4_node_24 = flags & 0x10 != 0;
        let v6_node_24 = flags & 0x20 != 0;

        let mut v6_jump_bits = d[11] as usize;
        if v6_jump_bits == 0 {
            v6_jump_bits = 16;
        }
        if !(8..=20).contains(&v6_jump_bits) {
            return Err(err(
                ErrorCode::InvalidParam,
                format!("v6_jump_bits out of range: {}", v6_jump_bits),
            ));
        }

        let pool_count = d[12] as usize;
        let pool_idx_size = d[13] as usize;
        if pool_idx_size != 2 && pool_idx_size != 3 {
            return Err(err(
                ErrorCode::InvalidParam,
                format!("pool_idx_size must be 2 or 3, got {}", pool_idx_size),
            ));
        }

        let geo_count = safe_read_u16(d, 14).unwrap() as usize;
        let row_count = safe_read_u32(d, 20).unwrap() as usize;
        let _v4_rec_count = safe_read_u32(d, 24).unwrap();
        let _v6_rec_count = safe_read_u32(d, 28).unwrap();
        let build_date = i32::from_le_bytes(d[32..36].try_into().unwrap());

        let hs = safe_read_u32(d, 36).unwrap();
        if hs != 192 {
            return Err(err(
                ErrorCode::BadHeader,
                format!("unexpected header size: {}", hs),
            ));
        }

        let off_row_schema = safe_read_u64(d, 40).unwrap();
        let off_group_schema = safe_read_u64(d, 48).unwrap();
        let off_v4_jump = safe_read_u64(d, 64).unwrap();
        let off_v4_nodes = safe_read_u64(d, 72).unwrap();
        let off_v6_jump = safe_read_u64(d, 80).unwrap();
        let off_v6_nodes = safe_read_u64(d, 88).unwrap();
        let off_ip_row = safe_read_u64(d, 96).unwrap();
        let off_geo_entries = safe_read_u64(d, 104).unwrap();
        let off_pools = safe_read_u64(d, 136).unwrap();
        let off_meta = safe_read_u64(d, 144).unwrap();

        let v4_node_count = safe_read_u32(d, 152).unwrap();
        let v6_node_count = safe_read_u32(d, 156).unwrap();
        let ip_row_size = safe_read_u32(d, 160).unwrap() as usize;
        if !(1..=64).contains(&ip_row_size) {
            return Err(err(
                ErrorCode::InvalidParam,
                format!("ip_row_size out of range [1,64]: {}", ip_row_size),
            ));
        }

        let geo_entry_group_count = safe_read_u32(d, 164).unwrap() as usize;
        if !(1..=255).contains(&geo_entry_group_count) {
            return Err(err(
                ErrorCode::InvalidParam,
                format!(
                    "geo_entry_group_count out of range [1,255]: {}",
                    geo_entry_group_count
                ),
            ));
        }

        fn check_offset(
            data_len: u64,
            offset: u64,
            required: u64,
            field: &'static str,
        ) -> Result<(), QzdbError> {
            let end = match offset.checked_add(required) {
                Some(end) => end,
                None => {
                    return Err(err(
                        ErrorCode::OutOfBounds,
                        format!("overflow at {}", field),
                    ));
                }
            };
            if end > data_len {
                return Err(err(
                    ErrorCode::OutOfBounds,
                    format!(
                        "section {} out of bounds (need {}, have {})",
                        field, end, data_len
                    ),
                ));
            }
            Ok(())
        }

        let v4_node_size = if v4_node_24 { 6u64 } else { 8u64 };
        let v6_node_size = if v6_node_24 { 6u64 } else { 8u64 };
        let v6_jump_size = (1u64 << v6_jump_bits) * 4;

        check_offset(data_len, off_v4_jump, 65536 * 4, "off_v4_jump")?;
        check_offset(
            data_len,
            off_v4_nodes,
            v4_node_count as u64 * v4_node_size,
            "off_v4_nodes",
        )?;
        check_offset(data_len, off_v6_jump, v6_jump_size, "off_v6_jump")?;
        check_offset(
            data_len,
            off_v6_nodes,
            v6_node_count as u64 * v6_node_size,
            "off_v6_nodes",
        )?;
        check_offset(
            data_len,
            off_ip_row,
            row_count as u64 * ip_row_size as u64,
            "off_ip_row",
        )?;
        if off_geo_entries > 0 {
            check_offset(data_len, off_geo_entries, 16, "off_geo_entries")?;
        }
        if off_pools > 0 {
            check_offset(data_len, off_pools, 4, "off_pools")?;
        }
        if off_meta > 0 {
            check_offset(data_len, off_meta, 4, "off_meta")?;
        }
        if off_group_schema > 0 {
            check_offset(data_len, off_group_schema, 2, "off_group_schema")?;
        }
        if off_row_schema > 0 {
            check_offset(data_len, off_row_schema, 1, "off_row_schema")?;
        }

        // ---- ROW_SCHEMA ----
        let mut row_geo_width = 3;
        let mut row_asn_width = 3;
        let mut row_usage_width = 0;
        let mut row_geo_offset = 0;
        let mut row_asn_offset = 3;
        let mut row_usage_offset = 6;
        if off_row_schema > 0 {
            let sp = off_row_schema as usize;
            let f_count = ro!(rget(d, sp), "row_schema.field_count")? as usize;
            let stride = ro!(rget(d, sp + 1), "row_schema.stride")? as usize;
            if !(1..=8).contains(&f_count)
                || stride != ip_row_size
                || sp + 4 + f_count * 4 > d.len()
            {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!("invalid ROW_SCHEMA: field_count={f_count}, stride={stride}, ip_row_size={ip_row_size}"),
                ));
            }
            let mut wpos = sp + 4;
            let mut g2 = 0usize;
            let mut a2 = 0usize;
            let mut u2 = 0usize;
            let mut go2 = 0usize;
            let mut ao2 = 0usize;
            let mut uo2 = 0usize;
            let mut used = vec![false; stride];
            let mut seen_mask: u8 = 0;
            for _ in 0..f_count {
                let fid = d[wpos];
                let w = d[wpos + 1] as usize;
                let foff = d[wpos + 2] as usize;
                if !(1..=4).contains(&w) || foff + w > stride {
                    return Err(err(
                        ErrorCode::Corrupted,
                        format!("invalid ROW_SCHEMA field width/offset: width={w}, offset={foff}"),
                    ));
                }
                for b in &mut used[foff..foff + w] {
                    if *b {
                        return Err(err(
                            ErrorCode::Corrupted,
                            format!("overlapping ROW_SCHEMA field offset: {foff}"),
                        ));
                    }
                    *b = true;
                }
                if fid < 8 {
                    if seen_mask & (1u8 << fid) != 0 {
                        return Err(err(
                            ErrorCode::Corrupted,
                            format!("duplicate ROW_SCHEMA field id: {fid}"),
                        ));
                    }
                    seen_mask |= 1u8 << fid;
                }
                if fid == 0 {
                    g2 = w;
                    go2 = foff;
                } else if fid == 1 {
                    a2 = w;
                    ao2 = foff;
                } else if fid == 2 {
                    u2 = w;
                    uo2 = foff;
                }
                wpos += 4;
            }
            if g2 == 0 {
                return Err(err(
                    ErrorCode::Corrupted,
                    "invalid ROW_SCHEMA: missing geo field",
                ));
            }
            row_geo_width = g2;
            row_asn_width = a2;
            row_usage_width = u2;
            row_geo_offset = go2;
            row_asn_offset = ao2;
            row_usage_offset = uo2;
        }

        // ---- 组入口偏移（头部 48 位） ----
        let mut group_entry_offsets = Vec::with_capacity(4);
        for i in 0..4 {
            group_entry_offsets.push(ro!(safe_read_u48(d, 168 + i * 6), "group_entry_offsets")?);
        }

        let gm_off = off_geo_entries as usize;
        let group_count_in_table = ro!(rget(d, gm_off), "geo_entries.group_count")? as usize;
        let mut gm_off = gm_off + 1;

        let mut actual_groups = group_count_in_table.min(1.max(geo_entry_group_count));
        if actual_groups > 4 {
            actual_groups = 4;
        }
        if actual_groups < 1 {
            return Err(err(ErrorCode::Corrupted, "group count is 0"));
        }
        if group_index >= actual_groups {
            return Err(err(
                ErrorCode::InvalidParam,
                format!(
                    "group_index {} out of range (groups={})",
                    group_index, actual_groups
                ),
            ));
        }

        let mut group_field_counts = vec![0; actual_groups];
        let mut group_entry_counts = vec![0; actual_groups];
        let mut group_dim_masks = vec![0u16; actual_groups];
        // GROUP_SCHEMA.groupId：每组自己的 one-hot 版本位掩码（FORMAT §10.2）。
        let mut group_ids: Vec<u16> = vec![0; actual_groups];

        for gi in 0..actual_groups {
            group_field_counts[gi] = ro!(rget(d, gm_off), "group_field_count")? as usize;
            gm_off += 1;
            group_entry_counts[gi] = ro!(safe_read_u32(d, gm_off), "group_entry_count")?;
            gm_off += 4;
            group_dim_masks[gi] = ro!(safe_read_u16(d, gm_off), "group_dim_mask")?;
            gm_off += 2;
        }

        // Fail-closed：GEO_ENTRIES 表的 group_field_count 超出解码槽位上限
        // MAX_GEO_FIELDS 的文件在加载期直接拒绝。旧行为是查询期
        // `fc.min(MAX_GEO_FIELDS)` 静默截断——release 构建下丢字段、
        // to_pipe 域数与 C#/Java 分叉，违背 fail-closed 契约。
        for (gi, &field_count) in group_field_counts.iter().enumerate().take(actual_groups) {
            if field_count == 0 || field_count > MAX_GEO_FIELDS {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!(
                        "group {} field count {} out of range [1, {}]",
                        gi, field_count, MAX_GEO_FIELDS
                    ),
                ));
            }
        }

        let mut group_strides = vec![0; actual_groups];
        let mut group_field_widths: Vec<Option<Vec<usize>>> = vec![None; actual_groups];
        let mut group_field_offsets: Vec<Option<Vec<usize>>> = vec![None; actual_groups];
        let mut group_field_native: Vec<Option<Vec<bool>>> = vec![None; actual_groups];
        let mut group_field_native_type: Vec<Option<Vec<usize>>> = vec![None; actual_groups];

        if off_group_schema > 0 {
            let mut sp = off_group_schema as usize;
            let gs_group_count = ro!(safe_read_u16(d, sp), "group_schema_count")? as usize;
            sp += 2;
            let max_gs = gs_group_count.min(actual_groups);
            for gi in 0..max_gs {
                group_ids[gi] = ro!(safe_read_u16(d, sp), "group_schema_group_id")?;
                sp += 2;
                let fld_count = ro!(safe_read_u16(d, sp), "group_field_count")? as usize;
                sp += 2;
                sp += 4;
                let stride = ro!(safe_read_u32(d, sp), "group_stride")? as usize;
                sp += 4;
                sp += 4;
                if gi < actual_groups {
                    if !(1..=4096).contains(&stride) {
                        return Err(err(
                            ErrorCode::Corrupted,
                            format!("invalid GROUP_SCHEMA stride for group {gi}: {stride}"),
                        ));
                    }
                    if !(1..=MAX_GEO_FIELDS).contains(&fld_count) {
                        return Err(err(
                            ErrorCode::Corrupted,
                            format!(
                                "GROUP_SCHEMA group {gi} field count {fld_count} out of range [1, {MAX_GEO_FIELDS}]"
                            ),
                        ));
                    }
                    if sp
                        .checked_add(fld_count * 12)
                        .is_none_or(|end| end > d.len())
                    {
                        return Err(err(
                            ErrorCode::OutOfBounds,
                            format!("GROUP_SCHEMA group {gi} fields out of bounds"),
                        ));
                    }
                    group_strides[gi] = stride;
                    let mut widths = vec![0; fld_count];
                    let mut offsets = vec![0; fld_count];
                    let mut natives = vec![false; fld_count];
                    let mut nat_types = vec![0; fld_count];
                    for fi in 0..fld_count {
                        // fieldId 只是槽位序号 0..N-1，不带跨档语义，读过即弃。
                        sp += 2;
                        widths[fi] = ro!(rget(d, sp), "group_field_width")? as usize;
                        sp += 1;
                        let ff = ro!(rget(d, sp), "group_field_flags")?;
                        sp += 1;
                        natives[fi] = (ff & 0x01) != 0;
                        nat_types[fi] = ((ff >> 1) & 0x03) as usize;
                        offsets[fi] = ro!(safe_read_u32(d, sp), "group_field_offset")? as usize;
                        sp += 4;
                        sp += 4;
                    }
                    group_field_widths[gi] = Some(widths);
                    group_field_offsets[gi] = Some(offsets);
                    group_field_native[gi] = Some(natives);
                    group_field_native_type[gi] = Some(nat_types);
                } else {
                    sp += fld_count * 12;
                }
            }
        }

        for g in 0..actual_groups {
            if group_strides[g] == 0 {
                group_strides[g] = group_field_counts[g] * pool_idx_size;
            }
            if group_field_widths[g].is_none() {
                group_field_widths[g] = Some(vec![pool_idx_size; group_field_counts[g]]);
            }
            if group_field_offsets[g].is_none() {
                group_field_offsets[g] = Some(
                    (0..group_field_counts[g])
                        .map(|i| i * pool_idx_size)
                        .collect(),
                );
            }
            if group_field_native[g].is_none() {
                group_field_native[g] = Some(vec![false; group_field_counts[g]]);
            }
            if group_field_native_type[g].is_none() {
                group_field_native_type[g] = Some(vec![0; group_field_counts[g]]);
            }
        }

        // 上面的补齐循环保证每个槽位都已填充；这里统一收口为具体类型，
        // 万一将来补齐逻辑被改坏也只会返回 Corrupted，而不会 panic。
        let mut group_field_widths = take_all(group_field_widths, "group_field_widths")?;
        let mut group_field_offsets = take_all(group_field_offsets, "group_field_offsets")?;
        let mut group_field_native = take_all(group_field_native, "group_field_native")?;
        let mut group_field_native_type =
            take_all(group_field_native_type, "group_field_native_type")?;

        for g in 0..actual_groups {
            for fi in 0..group_field_widths[g].len() {
                let width = group_field_widths[g][fi];
                let valid = if group_field_native[g][fi] {
                    match group_field_native_type[g][fi] {
                        0 => (1..=4).contains(&width),
                        1 => matches!(width, 4 | 8),
                        _ => false,
                    }
                } else {
                    (1..=4).contains(&width)
                };
                if !valid {
                    return Err(err(
                        ErrorCode::Corrupted,
                        format!(
                            "group {} field {} has invalid width {} for flags {} type {}",
                            g, fi, width, group_field_native[g][fi], group_field_native_type[g][fi]
                        ),
                    ));
                }
            }
        }

        // 关键不变量：字段数有两个来源——GEO_ENTRIES 表的 group_field_counts[g]
        // 与 GROUP_SCHEMA 的 fld_count。畸形文件可让二者不一致，而查询热路径
        // 以 group_field_counts[g] 为循环上界、直接下标访问 widths/offsets/...，
        // 长度不足即越界 panic。这里在解析期一次性对齐：不一致则该组回退到
        // pool_idx_size 默认布局，使 `len() == group_field_counts[g]` 恒成立，
        // 热路径因此无需任何逐次边界判断。
        for g in 0..actual_groups {
            let fc = group_field_counts[g];
            if group_field_widths[g].len() == fc
                && group_field_offsets[g].len() == fc
                && group_field_native[g].len() == fc
                && group_field_native_type[g].len() == fc
            {
                // 统一加载期校验：offset + width <= stride（防畸形文件越界读取）
                for fi in 0..fc {
                    let end = group_field_offsets[g][fi].checked_add(group_field_widths[g][fi]);
                    if end.is_none_or(|e| e > group_strides[g]) {
                        return Err(err(
                            ErrorCode::Corrupted,
                            format!(
                                "group {} field {} out of stride bounds (offset={} + width={} > stride={})",
                                g, fi, group_field_offsets[g][fi], group_field_widths[g][fi], group_strides[g]
                            ),
                        ));
                    }
                }
                continue;
            }
            if off_group_schema > 0 {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!(
                        "GROUP_SCHEMA group {} fieldCount {} != metadata fieldCount {}",
                        g,
                        group_field_widths[g].len(),
                        fc
                    ),
                ));
            }
            group_strides[g] = fc * pool_idx_size;
            group_field_widths[g] = vec![pool_idx_size; fc];
            group_field_offsets[g] = (0..fc).map(|i| i * pool_idx_size).collect();
            group_field_native[g] = vec![false; fc];
            group_field_native_type[g] = vec![0; fc];
        }

        // 关键不变量：GEO_ENTRIES 条目表的实际延展必须由文件长度背书。
        //
        // off_geo_entries 只在头部校验了段头 16 字节可读，而定位单条条目还要用到
        // group_entry_offsets[g]（头部 48 位）、group_strides[g]、group_entry_counts[g]，
        // 这三者全部直接来自文件且互不对账。畸形文件可令热路径的
        //     entry_off = off_geo_entries + group_entry_offsets[g] + entry_id * group_strides[g]
        // 在 usize 上溢出：debug 构建直接 panic（可被恶意 .qzdb 远程打崩），
        // release 构建靠整数回绕 + 下游 read_arr 的 checked_add 侥幸兜住——
        // 也就是说 release 的"安全"来自未声明的巧合，一旦部署方开启
        // `overflow-checks = true` 加固反而会崩。
        //
        // 这里在解析期把 entry_count 收敛到"文件里真实放得下"的条数：
        // 需满足 (n-1) * stride + span <= data_len - base，其中 span 为组内字段
        // 最远触达点。收敛之后 resolve_geo 的 `entry_id < group_entry_counts[gi]`
        // 判据即可推出 entry_off 恒 <= d.len()，热路径无需逐次判边界。
        for g in 0..actual_groups {
            let stride = group_strides[g];
            let span = group_field_offsets[g]
                .iter()
                .zip(group_field_widths[g].iter())
                .map(|(o, w)| o.saturating_add(*w))
                .max()
                .unwrap_or(0)
                .max(stride);
            let base = (off_geo_entries as usize).saturating_add(group_entry_offsets[g] as usize);
            let avail = d.len().saturating_sub(base);
            let fit: u32 = if base >= d.len() || span > avail {
                0
            } else {
                match (avail - span).checked_div(stride) {
                    // stride 为 0 不应发生（已在上方拒绝 fc=0 及 stride=0）；兜底收敛为 0。
                    None => 0,
                    Some(n) => n.saturating_add(1).min(u32::MAX as usize) as u32,
                }
            };
            if group_entry_counts[g] > fit {
                group_entry_counts[g] = fit;
            }
        }

        // ---- Meta / 档次 / 字段名（FORMAT §10.3 统一契约） ----
        //
        //   edition      1. GROUP_SCHEMA.groupId / Header.VersionMask 的 one-hot 位
        //                2. Metadata primary_version，或只有一项的 version_list
        //                3. 字段数唯一匹配（兜底）
        //                4. ""（unknown）—— 判定不出就不臆造
        //   field_names  1. Metadata field_names（基数与该组一致时）
        //                2. 已知档次且基数一致时用规范表
        //                3. field_0..field_N-1 占位符
        let meta = parse_metadata(d, off_meta);
        let version = meta.version_name;
        let description = meta.description;

        let mut group_field_names: Vec<Vec<String>> = Vec::with_capacity(actual_groups);
        let mut group_editions: Vec<&'static str> = Vec::with_capacity(actual_groups);
        let mut group_edition_sources: Vec<&'static str> = Vec::with_capacity(actual_groups);
        let mut group_name_sources: Vec<&'static str> = Vec::with_capacity(actual_groups);

        // Metadata 里的档次名（type 4 优先，其次只有一项的 type 1 列表）。
        let meta_edition: String = {
            let pv = meta.primary_version.trim();
            if !pv.is_empty() {
                pv.to_string()
            } else {
                let tokens: Vec<&str> = version
                    .split(',')
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .collect();
                if tokens.len() == 1 {
                    tokens[0].to_string()
                } else {
                    String::new()
                }
            }
        };

        for g in 0..actual_groups {
            let num_fields = group_field_counts[g];

            // edition：先用本组自己的掩码，再回落到文件级掩码
            let mask = if group_ids[g] != 0 {
                group_ids[g]
            } else {
                version_mask
            };
            let mut edition: &'static str = edition_from_mask(mask);
            let mut source: &'static str = EDITION_SOURCE_VERSION_MASK;
            if edition.is_empty() && !meta_edition.is_empty() {
                // 只接受规范表里已知的档次名，避免把任意字符串当档次外传。
                if let Some(known) = EDITION_BY_BIT.iter().find(|e| **e == meta_edition) {
                    edition = known;
                    source = EDITION_SOURCE_METADATA;
                }
            }
            if edition.is_empty() {
                edition = edition_by_field_count(num_fields);
                source = if edition.is_empty() {
                    EDITION_SOURCE_UNKNOWN
                } else {
                    EDITION_SOURCE_INFERRED
                };
            }

            // 字段名
            let (names, names_source) = if meta.field_names.len() == num_fields && num_fields > 0 {
                (meta.field_names.clone(), FIELD_NAMES_SOURCE_METADATA)
            } else {
                match edition_field_names(edition) {
                    Some(canon) if canon.len() == num_fields => (
                        canon.iter().map(|s| s.to_string()).collect(),
                        FIELD_NAMES_SOURCE_EDITION,
                    ),
                    _ => (
                        synthetic_field_names(num_fields),
                        FIELD_NAMES_SOURCE_SYNTHETIC,
                    ),
                }
            };

            group_field_names.push(names);
            group_editions.push(edition);
            group_edition_sources.push(source);
            group_name_sources.push(names_source);
        }

        let edition = group_editions[group_index].to_string();
        let edition_source = group_edition_sources[group_index];
        let field_names_source = group_name_sources[group_index];
        let schema = GeoSchema::new(group_field_names[group_index].clone());

        // ---- 维度掩码修复 ----
        // 只看该组解析出来的字段名里有没有 asn。fieldId 只是槽位序号（0..N-1），
        // 不带任何跨档语义，绝不可用来判定维度。
        let asn_key = normalize_key("asn");
        for (g, dim_mask) in group_dim_masks.iter_mut().enumerate() {
            if *dim_mask != 0 {
                continue;
            }
            let has_asn = group_field_names
                .get(g)
                .map(|names| names.iter().any(|n| normalize_key(n) == asn_key))
                .unwrap_or(false);
            *dim_mask = if has_asn { 0x02 } else { 0x01 };
        }

        // ---- pools (eager) ----
        let pools = parse_pools(
            d,
            &group_field_counts,
            &group_field_native,
            &group_field_names,
            off_pools,
            off_meta,
            &off_row_schema,
            pool_idx_size,
        )?;

        // ---- 构建元数据字符串 ----
        // 数据期号 / 覆盖范围（FORMAT §8.2）：Metadata TLV type=5(data_month)、
        // type=6(scope) 为权威来源；Header BuildDate 仅作回落，build_time 始终取自它。
        let (fallback_month, build_time) = if build_date > 0 {
            let y = build_date / 10000;
            let m = (build_date / 100) % 100;
            let dd = build_date % 100;
            (
                format!("{:04}-{:02}", y, m),
                format!("{:04}-{:02}-{:02}", y, m, dd),
            )
        } else {
            (String::new(), String::new())
        };
        let data_month = if meta.data_month.is_empty() {
            fallback_month
        } else {
            meta.data_month
        };
        let scope = meta.scope;

        // CRC 惰性化：仅 verify_crc 时同步计算（扫全文件）；关闭校验的加载/
        // 热更新不再无条件付 122MB≈120-250ms 的表驱动扫描。verify_crc()/
        // get_file_hash() 首次调用时经 OnceLock 惰性补算并缓存。
        let canonical_crc = OnceLock::new();
        if verify_crc {
            let canonical_crc = canonical_crc.get_or_init(|| compute_canonical_crc(d));
            let stored = safe_read_u32(d, 16).unwrap_or(0);
            if stored != *canonical_crc {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!(
                        "CRC32 mismatch: stored=0x{:08x} calculated=0x{:08x}",
                        stored, canonical_crc
                    ),
                ));
            }
        }

        Ok(SnapshotInner {
            data,
            group_index,
            _flags: flags,
            has_v4,
            has_v6,
            v4_node_24,
            v6_node_24,
            v6_jump_bits,
            pool_count,
            _pool_idx_size: pool_idx_size,
            _geo_count: geo_count,
            row_count,
            v4_node_count,
            v6_node_count,
            ip_row_size,
            row_geo_width,
            row_asn_width,
            row_usage_width,
            row_geo_offset,
            row_asn_offset,
            row_usage_offset,
            off_v4_jump,
            off_v4_nodes,
            off_v6_jump,
            off_v6_nodes,
            off_ip_row,
            off_geo_entries,
            _off_pools: off_pools,
            _off_meta: off_meta,
            off_row_schema,
            _off_group_schema: off_group_schema,
            group_field_counts,
            group_entry_counts,
            group_dim_masks,
            group_entry_offsets,
            group_strides,
            group_field_widths,
            group_field_offsets,
            group_field_native,
            group_field_native_type,
            pools,
            schema,
            version,
            description,
            data_month,
            build_time,
            scope,
            edition,
            version_mask,
            edition_source,
            field_names_source,
            canonical_crc,
            entry_flags: OnceLock::new(),
            generation: next_geo_gen(),
        })
    }

    // ---- Trie 子节点读取（保留哨兵位） ----
    #[inline(always)]
    fn get_v4_child(&self, node_idx: u32, bit: u32) -> u32 {
        if node_idx >= self.v4_node_count {
            return 0;
        }
        if self.v4_node_24 {
            let off =
                self.off_v4_nodes as usize + node_idx as usize * 6 + if bit == 0 { 0 } else { 3 };
            let v = safe_read_u24(self.data.as_slice(), off).unwrap_or(0);
            if v & 0x800000 != 0 {
                (v & 0x7FFFFF) | SENTINEL
            } else {
                v
            }
        } else {
            let off = self.off_v4_nodes as usize + node_idx as usize * 8 + bit as usize * 4;
            safe_read_u32(self.data.as_slice(), off).unwrap_or(0)
        }
    }

    #[inline(always)]
    fn get_v6_child(&self, node_idx: u32, bit: u32) -> u32 {
        if node_idx >= self.v6_node_count {
            return 0;
        }
        if self.v6_node_24 {
            let off =
                self.off_v6_nodes as usize + node_idx as usize * 6 + if bit == 0 { 0 } else { 3 };
            let v = safe_read_u24(self.data.as_slice(), off).unwrap_or(0);
            if v & 0x800000 != 0 {
                (v & 0x7FFFFF) | SENTINEL
            } else {
                v
            }
        } else {
            let off = self.off_v6_nodes as usize + node_idx as usize * 8 + bit as usize * 4;
            safe_read_u32(self.data.as_slice(), off).unwrap_or(0)
        }
    }

    /// V4 Trie 行走，返回 (row_id, 前缀长度)；未命中返回 None。row_id 已剥离 SENTINEL。
    fn trie_walk_v4(&self, ip: u32) -> Option<(u32, u8)> {
        if !self.has_v4 || self.off_v4_jump == 0 {
            return None;
        }
        let hi16 = ((ip >> 16) & 0xFFFF) as usize;
        let ptr = safe_read_u32(self.data.as_slice(), self.off_v4_jump as usize + hi16 * 4)?;
        if ptr == 0 {
            return None;
        }
        if ptr & SENTINEL != 0 {
            return self.walk_v4_depth(ip, 0, 0, 16);
        }
        self.walk_v4_depth(ip, ptr, 16, 32)
    }

    fn walk_v4_depth(
        &self,
        ip: u32,
        mut idx: u32,
        start_depth: u8,
        max_depth: u8,
    ) -> Option<(u32, u8)> {
        if start_depth >= max_depth {
            return None;
        }
        let mut depth = start_depth;
        while depth < max_depth {
            if idx >= self.v4_node_count {
                return None;
            }
            let bit = (ip >> (31 - depth)) & 1;
            let child = self.get_v4_child(idx, bit);
            if child == 0 {
                return None;
            }
            if child & SENTINEL != 0 {
                return Some((child & SENTINEL_MASK_31, depth + 1));
            }
            idx = child;
            depth += 1;
        }
        None
    }

    /// V6 Trie 行走，返回 (row_id, 前缀长度)。
    fn trie_walk_v6(&self, bytes: &[u8; 16]) -> Option<(u32, u8)> {
        if !self.has_v6 || self.off_v6_jump == 0 {
            return None;
        }
        let idx_jump = if self.v6_jump_bits <= 32 && self.v6_jump_bits > 0 {
            let mut prefix = [0u8; 4];
            prefix.copy_from_slice(&bytes[..4]);
            (u32::from_be_bytes(prefix) >> (32 - self.v6_jump_bits)) as usize
        } else {
            let shift = 128 - self.v6_jump_bits;
            ((u128::from_be_bytes(*bytes) >> shift) & ((1u128 << self.v6_jump_bits) - 1)) as usize
        };
        let ptr = safe_read_u32(
            self.data.as_slice(),
            self.off_v6_jump as usize + idx_jump * 4,
        )?;
        if ptr == 0 {
            return None;
        }
        if ptr & SENTINEL != 0 {
            // 跳表级哨兵:该行的真实前缀可能短于跳表位数(短范围行挂在 trie 浅层),
            // 跳表深度不是真实前缀。从根重走 [0, jump_bits) 恢复真实前缀,与 Go
            // lookupV6PrefixLen / C lookup_v6_prefix_len 完全一致。旧实现直接返回
            // 深度 0,实测 fe80::1 误报 ::/0(真值 fe80::/10)。
            return self.walk_v6_depth(bytes, 0, 0, self.v6_jump_bits as u8);
        }
        self.walk_v6_depth(bytes, ptr, self.v6_jump_bits as u8, 128)
    }

    /// V4 行号快查（find / lookup_row_id 路径）。跳表条目带 SENTINEL 即终止叶子，
    /// 低 31 位就是 row_id，直接返回（QZDB_FORMAT.md §4 SearchV4；与 C/Java/C#/Node/PHP 一致）。
    /// CIDR 反查需要前缀长度，走 trie_walk_v4。
    fn trie_row_v4(&self, ip: u32) -> Option<u32> {
        if !self.has_v4 || self.off_v4_jump == 0 {
            return None;
        }
        let hi16 = ((ip >> 16) & 0xFFFF) as usize;
        let ptr = safe_read_u32(self.data.as_slice(), self.off_v4_jump as usize + hi16 * 4)?;
        if ptr == 0 {
            return None;
        }
        if ptr & SENTINEL != 0 {
            return Some(ptr & SENTINEL_MASK_31);
        }
        let mut idx = ptr;
        let mut suffix = (ip & 0xFFFF) << 16;
        for _ in 0..16 {
            let bit = (suffix >> 31) & 1;
            let child = self.get_v4_child(idx, bit);
            if child == 0 {
                return None;
            }
            if child & SENTINEL != 0 {
                return Some(child & SENTINEL_MASK_31);
            }
            idx = child;
            suffix <<= 1;
        }
        None
    }

    /// V6 行号快查（find / lookup_row_id 路径）。跳表条目带 SENTINEL 即终止叶子，
    /// 低 31 位就是 row_id，直接返回（QZDB_FORMAT.md §4 SearchV6；与 C/Java/C#/Node/PHP 一致）。
    fn trie_row_v6(&self, bytes: &[u8; 16]) -> Option<u32> {
        if !self.has_v6 || self.off_v6_jump == 0 {
            return None;
        }
        let idx_jump = if self.v6_jump_bits <= 32 && self.v6_jump_bits > 0 {
            let mut prefix = [0u8; 4];
            prefix.copy_from_slice(&bytes[..4]);
            (u32::from_be_bytes(prefix) >> (32 - self.v6_jump_bits)) as usize
        } else {
            let shift = 128 - self.v6_jump_bits;
            ((u128::from_be_bytes(*bytes) >> shift) & ((1u128 << self.v6_jump_bits) - 1)) as usize
        };
        let ptr = safe_read_u32(
            self.data.as_slice(),
            self.off_v6_jump as usize + idx_jump * 4,
        )?;
        if ptr == 0 {
            return None;
        }
        if ptr & SENTINEL != 0 {
            return Some(ptr & SENTINEL_MASK_31);
        }
        let mut idx = ptr;
        let mut depth = self.v6_jump_bits as u8;
        while depth < 128 {
            if idx >= self.v6_node_count {
                return None;
            }
            let bit = ((bytes[(depth >> 3) as usize] as u32) >> (7 - (depth & 7))) & 1;
            let child = self.get_v6_child(idx, bit);
            if child == 0 {
                return None;
            }
            if child & SENTINEL != 0 {
                return Some(child & SENTINEL_MASK_31);
            }
            idx = child;
            depth += 1;
        }
        None
    }

    fn walk_v6_depth(
        &self,
        bytes: &[u8; 16],
        mut idx: u32,
        start_depth: u8,
        max_depth: u8,
    ) -> Option<(u32, u8)> {
        if start_depth >= max_depth {
            return None;
        }
        let mut depth = start_depth;
        while depth < max_depth {
            if idx >= self.v6_node_count {
                return None;
            }
            let bit = ((bytes[(depth >> 3) as usize] as u32) >> (7 - (depth & 7))) & 1;
            let child = self.get_v6_child(idx, bit);
            if child == 0 {
                return None;
            }
            if child & SENTINEL != 0 {
                return Some((child & SENTINEL_MASK_31, depth + 1));
            }
            idx = child;
            depth += 1;
        }
        None
    }

    #[inline(always)]
    fn read_uint_width(&self, off: usize, width: usize) -> u32 {
        safe_read_uint_width(self.data.as_slice(), off, width)
    }

    fn read_ip_row(&self, row_id: u32) -> (u32, u32, u32) {
        if row_id == 0 || row_id >= self.row_count as u32 {
            return (0, 0, 0);
        }
        let off = self.off_ip_row as usize + row_id as usize * self.ip_row_size;
        let d = self.data.as_slice();
        if self.off_row_schema > 0 {
            let geo_id = safe_read_uint_width(d, off + self.row_geo_offset, self.row_geo_width);
            let asn_id = if self.row_asn_width > 0 {
                safe_read_uint_width(d, off + self.row_asn_offset, self.row_asn_width)
            } else {
                0
            };
            let usage_id = if self.row_usage_width > 0 {
                safe_read_uint_width(d, off + self.row_usage_offset, self.row_usage_width)
            } else {
                0
            };
            (geo_id, asn_id, usage_id)
        } else {
            let geo_id = safe_read_u24(d, off).unwrap_or(0);
            let asn_id = safe_read_u24(d, off + 3).unwrap_or(0);
            let usage_id = if self.ip_row_size >= 9 {
                safe_read_u24(d, off + 6).unwrap_or(0)
            } else {
                0
            };
            (geo_id, asn_id, usage_id)
        }
    }

    fn resolve_row_id(&self, row_id: u32) -> Option<Arc<GeoInfo>> {
        self.resolve_row_id_entry(row_id).and_then(|e| self.resolve_geo_shared(e))
    }

    /// 字段名 → 文件内下标（归一化匹配，零堆分配）；未知字段返回 None。
    pub fn field_index(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        self.schema
            .field_names
            .iter()
            .position(|n| normalized_eq(name, n))
    }

    /// 解析 IP → rowId（0 = 未命中 / 非法）。
    #[inline]
    fn parsed_row_id(&self, parsed: &ParsedIp) -> u32 {
        match parsed {
            ParsedIp::V4(v4) => self.trie_row_v4(*v4).unwrap_or(0),
            ParsedIp::V6(bytes) => self.trie_row_v6(bytes).unwrap_or(0),
        }
    }

    /// 单字段直读：跳过整条 GeoEntry 解码与 GeoInfo 构造。
    ///
    /// 字符串池字段返回 `FieldVal::Arc`（`Arc<str>` 计数递增，零堆分配）；
    /// 原生数值字段走 32 字节栈内联缓冲（`FieldVal::Inline`，零堆分配）。
    pub fn find_field(&self, ip: impl ToIp, field: &str) -> Option<FieldVal<'static>> {
        let fi = self.field_index(field)?;
        self.find_field_by_index(ip, fi)
    }

    /// 按预解析下标单字段直读（配合 `field_index` 进热循环）。
    pub fn find_field_by_index(
        &self,
        ip: impl ToIp,
        field_index: usize,
    ) -> Option<FieldVal<'static>> {
        let parsed = ip.to_parsed_ip()?;
        let row_id = self.parsed_row_id(&parsed);
        if row_id == 0 {
            return None;
        }
        let entry_id = self.resolve_row_id_entry(row_id)?;
        self.read_field_val(entry_id, field_index)
    }

    /// parsed → owned GeoInfo（批量路径在固定快照上复用）。
    fn resolve_parsed(&self, parsed: &ParsedIp) -> Option<GeoInfo> {
        let row_id = self.parsed_row_id(parsed);
        if row_id == 0 {
            return None;
        }
        self.resolve_row_id_entry(row_id)
            .and_then(|e| self.resolve_geo_owned(e))
    }

    /// 从单条 GeoEntry 直读一个字段（不走解码缓存、不构造 GeoInfo）。
    fn read_field_val(&self, entry_id: u32, fi: usize) -> Option<FieldVal<'static>> {
        let gi = self.group_index;
        let fc = *self.group_field_counts.get(gi)?;
        if entry_id == 0 || fi >= fc {
            return None;
        }
        if entry_id as usize >= *self.group_entry_counts.get(gi)? as usize {
            return None;
        }
        let stride = *self.group_strides.get(gi)?;
        if stride == 0 {
            return None;
        }
        let entry_off = entry_off_of(
            self.off_geo_entries,
            self.group_entry_offsets[gi],
            entry_id,
            stride,
        );
        let d = self.data.as_slice();
        if entry_off > d.len() || stride > d.len() - entry_off {
            return None;
        }
        let w = *self.group_field_widths.get(gi)?.get(fi)?;
        let foff = *self.group_field_offsets.get(gi)?.get(fi)?;
        if w == 0 || foff > stride || w > stride - foff {
            return None;
        }
        let fo = entry_off.saturating_add(foff);
        let native = *self.group_field_native.get(gi)?.get(fi)?;
        if native {
            let nat_type = *self.group_field_native_type.get(gi)?.get(fi)?;
            let mut buf = [0u8; 32];
            let fmt = if nat_type == 1 {
                if w == 4 {
                    let bits = safe_read_u32(d, fo).unwrap_or(0);
                    fmt_native_float_buf(f32::from_bits(bits) as f64, &mut buf)
                } else {
                    let bits = safe_read_u64(d, fo).unwrap_or(0);
                    fmt_native_float_buf(f64::from_bits(bits), &mut buf)
                }
            } else {
                Some(fmt_uint_buf(self.read_uint_width(fo, w), &mut buf))
            };
            return Some(match fmt {
                Some(len) => FieldVal::Inline(InlineBuf::new(buf, len as u8)),
                None => {
                    // 与 build_geo_data 一致：超长原生浮点回退堆格式化（合法数据不可达）。
                    let f = if w == 4 {
                        f32::from_bits(safe_read_u32(d, fo).unwrap_or(0)) as f64
                    } else {
                        f64::from_bits(safe_read_u64(d, fo).unwrap_or(0))
                    };
                    FieldVal::Arc(Arc::from(fmt_native_float(f)))
                }
            });
        }
        let idx = self.read_uint_width(fo, w) as usize;
        let pools = self.pools.get(gi)?;
        match pools.get(fi).and_then(|pool| pool.get(idx)) {
            Some(v) => Some(FieldVal::Arc(Arc::clone(v))),
            None => Some(FieldVal::EMPTY),
        }
    }

    fn resolve_row_id_entry(&self, row_id: u32) -> Option<u32> {
        let (geo_id, asn_id, usage_id) = self.read_ip_row(row_id);
        let mask = *self.group_dim_masks.get(self.group_index)?;
        let entry_id = if mask & 0x02 != 0 {
            asn_id
        } else if mask & 0x04 != 0 {
            usage_id
        } else {
            geo_id
        };
        if entry_id == 0 {
            return None;
        }
        Some(entry_id)
    }

    /// 存在性判定：`resolve_row_id` 的可达性前缀（行寻址 + 条目有效性），
    /// 不触碰解码缓存、不分配、不抛错。与 `find_*` 的命中判定逐分支一致
    /// （trie 命中 + row 非零 + entry 非零且在界内），因此
    /// `contains_*(x) == find_*(x).is_some()` 恒成立，见 `tests/contains.rs`。
    /// 只读热路径：无共享原子写、无堆分配，多线程线性扩展。
    fn row_resolvable(&self, row_id: u32) -> bool {
        let (geo_id, asn_id, usage_id) = self.read_ip_row(row_id);
        let mask = match self.group_dim_masks.get(self.group_index) {
            Some(m) => *m,
            None => return false,
        };
        let entry_id = if mask & 0x02 != 0 {
            asn_id
        } else if mask & 0x04 != 0 {
            usage_id
        } else {
            geo_id
        };
        if entry_id == 0 {
            return false;
        }
        match self.group_entry_counts.get(self.group_index) {
            Some(&n) => entry_id < n,
            None => false,
        }
    }

    /// 解析为线程本地缓存句柄（owned 与 shared 查询共用）。
    ///
    /// 命中：克隆线程私有的 `Arc<GeoInfo>`（引用计数只在本核 L1 缓存行变化）。
    /// 未命中：私有解码后入表。查询路径对本快照/共享缓存状态零写入。
    /// entry 界外返回 None（与旧 resolve_geo 边界一致）。
    #[inline]
    fn resolve_geo_shared(&self, entry_id: u32) -> Option<Arc<GeoInfo>> {
        if entry_id == 0 || entry_id >= self.group_entry_counts[self.group_index] {
            return None;
        }
        let generation = self.generation;
        geo_local_lookup(generation, entry_id, || Some(self.build_geo(entry_id)))
    }

    /// owned 查询的解析路径：克隆内层 `Arc<GeoData>`（该单元必然为本线程
    /// 私有创建——见 geo_local_lookup），单计数 +1/-1 落本核 L1，零堆分配。
    #[inline]
    fn resolve_geo_owned(&self, entry_id: u32) -> Option<GeoInfo> {
        self.resolve_geo_shared(entry_id)
            .map(|a| (*a).clone())
    }

    #[inline]
    pub(crate) fn resolve_geo_ref(&self, entry_id: u32) -> Option<GeoInfoRef<'_>> {
        let geo = self.resolve_geo_shared(entry_id)?;
        if !geo.inner.ref_safe {
            return None;
        }
        Some(GeoInfoRef {
            inner: Arc::clone(&geo.inner),
            _anchor: std::marker::PhantomData,
        })
    }

    /// 构造 owned 数据体（线程本地缓存 miss 时调用，每线程每 entry 一次）。
    ///
    /// 值全部为 `FieldVal<'static>`：池字段为快照池的 `FieldVal::Arc(Arc<str>)`（零 `Box::leak`）；
    /// 数字/浮点字段在栈缓冲内格式化为 `InlineBuf`（与 `resolve_geo_ref` 同构）。
    /// 命中路径全在线程本地缓存（零跨核共享写）；`pipe` 惰性化交给 `GeoData::build_pipe_text`。
    fn build_geo_data(&self, entry_id: u32) -> Arc<GeoData> {
        let gi = self.group_index;
        let fc = self.group_field_counts[gi];
        let entry_off = entry_off_of(
            self.off_geo_entries,
            self.group_entry_offsets[gi],
            entry_id,
            self.group_strides[gi],
        );
        let d = self.data.as_slice();
        let widths = &self.group_field_widths[gi];
        let offsets = &self.group_field_offsets[gi];
        let natives = &self.group_field_native[gi];
        let nat_types = &self.group_field_native_type[gi];
        let pools = &self.pools[gi];
        let mut ref_safe = true;
        let mut values: Vec<FieldVal<'static>> = Vec::with_capacity(fc);
        for i in 0..fc {
            let w = widths[i];
            let fo = entry_off.saturating_add(offsets[i]);
            let val = if natives[i] {
                let mut buf = [0u8; 32];
                let fmt = if nat_types[i] == 1 {
                    if w == 4 {
                        let bits = safe_read_u32(d, fo).unwrap_or(0);
                        fmt_native_float_buf(f32::from_bits(bits) as f64, &mut buf)
                    } else {
                        let bits = safe_read_u64(d, fo).unwrap_or(0);
                        fmt_native_float_buf(f64::from_bits(bits), &mut buf)
                    }
                } else {
                    Some(fmt_uint_buf(self.read_uint_width(fo, w), &mut buf))
                };
                match fmt {
                    Some(len) => FieldVal::Inline(InlineBuf::new(buf, len as u8)),
                    None => {
                        // 缓冲装不下（仅当 {:.6}/{:.0} 大值浮点 >32B；合法数据
                        // 不可达，坏数据/hostile 构造）。契约（FORMAT §10.5 原生标量
                        // 浮点与零拷贝视图 fail-closed 约定）要求 owned 路径给全量字符串
                        // 不截断、ref 路径拒绝：此处回退一次堆格式化，生成 Arc<str>，
                        // 随快照与响应释放自动回收，零全局内存泄漏。
                        ref_safe = false;
                        let f = if w == 4 {
                            f32::from_bits(safe_read_u32(d, fo).unwrap_or(0)) as f64
                        } else {
                            f64::from_bits(safe_read_u64(d, fo).unwrap_or(0))
                        };
                        let text = fmt_native_float(f);
                        FieldVal::Arc(Arc::from(text))
                    }
                }
            } else {
                let idx = self.read_uint_width(fo, w) as usize;
                if i < pools.len() && idx < pools[i].len() {
                    FieldVal::Arc(Arc::clone(&pools[i][idx]))
                } else {
                    FieldVal::EMPTY
                }
            };
            values.push(val);
        }
        Arc::new(GeoData {
            schema: Arc::clone(&self.schema),
            values: values.into_boxed_slice(),
            pipe: OnceLock::new(),
            ref_safe,
        })
    }

    /// owned/shared 共用的成品构建：GeoData 包一层 `GeoInfo` 句柄再上 Arc。
    fn build_geo(&self, entry_id: u32) -> Arc<GeoInfo> {
        Arc::new(GeoInfo { inner: self.build_geo_data(entry_id) })
    }

    /// 零拷贝查询：返回借用视图 `GeoInfoRef`。
    pub fn find_ref(&self, ip: impl ToIp) -> Option<GeoInfoRef<'_>> {
        let parsed = ip.to_parsed_ip()?;
        match parsed {
            ParsedIp::V4(v4) => self.find_uint_ref(v4),
            ParsedIp::V6(b) => self.find_v6_bytes_ref(&b),
        }
    }

    /// `find_ref` 的同义方法。
    pub fn find_ref_ip(&self, ip: impl ToIp) -> Option<GeoInfoRef<'_>> {
        self.find_ref(ip)
    }

    pub fn find_ref_v4(&self, ip: u32) -> Option<GeoInfoRef<'_>> {
        self.find_uint_ref(ip)
    }

    pub fn find_ref_v6(&self, ip: u128) -> Option<GeoInfoRef<'_>> {
        if !self.has_v6 {
            return None;
        }
        let b = ip.to_be_bytes();
        self.find_v6_bytes_ref(&b)
    }

    pub fn find_ref_bytes<'a>(&'a self, ip_bytes: &[u8]) -> Option<GeoInfoRef<'a>> {
        match ip_bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip_bytes);
                if is_ipv4_mapped_v6(&b) {
                    let v4 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                    self.find_uint_ref(v4)
                } else {
                    self.find_v6_bytes_ref(&b)
                }
            }
            4 => {
                let v4 = u32::from_be_bytes([ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]]);
                self.find_uint_ref(v4)
            }
            _ => None,
        }
    }

    pub fn find_ref_uint(&self, ip: u32) -> Option<GeoInfoRef<'_>> {
        self.find_uint_ref(ip)
    }

    pub fn find_uint_ref(&self, ip: u32) -> Option<GeoInfoRef<'_>> {
        if !self.has_v4 {
            return None;
        }
        let rid = self.trie_row_v4(ip)?;
        if rid == 0 {
            return None;
        }
        let (geo_id, asn_id, usage_id) = self.read_ip_row(rid);
        let mask = *self.group_dim_masks.get(self.group_index)?;
        let entry_id = if mask & 0x02 != 0 {
            asn_id
        } else if mask & 0x04 != 0 {
            usage_id
        } else {
            geo_id
        };
        self.resolve_geo_ref(entry_id)
    }

    pub fn find_v6_bytes_ref<'a>(&'a self, bytes: &[u8; 16]) -> Option<GeoInfoRef<'a>> {
        if !self.has_v6 {
            return None;
        }
        let rid = self.trie_row_v6(bytes)?;
        if rid == 0 {
            return None;
        }
        let (geo_id, asn_id, usage_id) = self.read_ip_row(rid);
        let mask = *self.group_dim_masks.get(self.group_index)?;
        let entry_id = if mask & 0x02 != 0 {
            asn_id
        } else if mask & 0x04 != 0 {
            usage_id
        } else {
            geo_id
        };
        self.resolve_geo_ref(entry_id)
    }

    /// IP 查询（拥有所有权实体）。
    pub fn find(&self, ip_str: &str) -> Option<GeoInfo> {
        let parsed = parse_ip(ip_str)?;
        match parsed {
            ParsedIp::V4(v4) => self.find_uint_inner(v4),
            ParsedIp::V6(b) => self.find_v6_bytes_inner(&b),
        }
    }

    pub fn find_ip(&self, ip: impl ToIp) -> Option<GeoInfo> {
        let parsed = ip.to_parsed_ip()?;
        match parsed {
            ParsedIp::V4(v4) => self.find_uint_inner(v4),
            ParsedIp::V6(b) => self.find_v6_bytes_inner(&b),
        }
    }

    pub fn find_uint(&self, ip: u32) -> Option<GeoInfo> {
        self.find_uint_inner(ip)
    }

    pub fn find_v6(&self, ip: u128) -> Option<GeoInfo> {
        if !self.has_v6 {
            return None;
        }
        let b = ip.to_be_bytes();
        self.find_v6_bytes_inner(&b)
    }

    pub fn find_bytes(&self, ip_bytes: &[u8]) -> Option<GeoInfo> {
        match ip_bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip_bytes);
                if is_ipv4_mapped_v6(&b) {
                    let v4 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                    self.find_uint_inner(v4)
                } else {
                    self.find_v6_bytes_inner(&b)
                }
            }
            4 => {
                let v4 = u32::from_be_bytes([ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]]);
                self.find_uint_inner(v4)
            }
            _ => None,
        }
    }

    fn find_uint_inner(&self, ip: u32) -> Option<GeoInfo> {
        self.resolve_row_id_entry(self.trie_row_v4(ip)?)
            .and_then(|e| self.resolve_geo_owned(e))
    }

    fn find_v6_bytes_inner(&self, bytes: &[u8; 16]) -> Option<GeoInfo> {
        self.resolve_row_id_entry(self.trie_row_v6(bytes)?)
            .and_then(|e| self.resolve_geo_owned(e))
    }

    fn find_shared_parsed(&self, parsed: &ParsedIp) -> Option<Arc<GeoInfo>> {
        match parsed {
            ParsedIp::V4(ip) => self
                .trie_row_v4(*ip)
                .and_then(|row_id| self.resolve_row_id(row_id)),
            ParsedIp::V6(bytes) => self
                .trie_row_v6(bytes)
                .and_then(|row_id| self.resolve_row_id(row_id)),
        }
    }

    fn find_shared(&self, ip_str: &str) -> Option<Arc<GeoInfo>> {
        self.find_shared_parsed(&parse_ip(ip_str)?)
    }

    fn find_shared_ip(&self, ip: impl ToIp) -> Option<Arc<GeoInfo>> {
        self.find_shared_parsed(&ip.to_parsed_ip()?)
    }

    /// 字段投影查询（API_CONTRACT §二.3，Java golden 对齐）：
    /// 1. 输出字段名与顺序 = 调用方输入原样（含重复字段、未知字段）；
    /// 2. 未知字段在该位置补 ""，不跳过、不报错；
    /// 3. 重复字段保留，不去重（`get()` 取首次出现，与其他语言 setdefault 一致）；
    /// 4. 全部未知仍返回非空 GeoInfo（值全 ""），不得返回 None；
    /// 5. 数据从解码缓存的全字段结果切片（骑缓存，勿绕过）——投影只做
    ///    Arc 切片，不再逐字段重解码。
    fn resolve_fields(&self, row_id: u32, fields: &[&str]) -> Option<GeoInfo> {
        let full = self.resolve_row_id(row_id)?;
        let mut names: Vec<String> = Vec::with_capacity(fields.len());
        let mut values: Vec<FieldVal<'static>> = Vec::with_capacity(fields.len());
        let mut nmap: HashMap<String, usize> = HashMap::with_capacity(fields.len());
        let mut nidx: Vec<usize> = Vec::new();
        for f in fields {
            let key = normalize_key(f);
            // 防御性：norm_map 索引恒落在 values 内；畸形快照下未知化而非 panic
            let hit: Option<(usize, FieldVal<'static>)> = full
                .inner
                .schema
                .norm_map
                .get(&key)
                .copied()
                .and_then(|i| full.inner.values.get(i).cloned().map(|v| (i, v)));
            nmap.entry(key).or_insert(names.len());
            match hit {
                Some((i, v)) => {
                    if is_numeric_field_name(&full.inner.schema.field_names[i]) {
                        nidx.push(names.len());
                    }
                    names.push((*f).to_string());
                    values.push(v);
                }
                None => {
                    names.push((*f).to_string());
                    values.push(FieldVal::EMPTY);
                }
            }
        }
        if names.is_empty() {
            return None;
        }
        let numeric_mask = build_numeric_mask(&nidx);
        Some(GeoInfo {
            inner: Arc::new(GeoData {
                schema: Arc::new(GeoSchema {
                    field_names: names.into_boxed_slice(),
                    norm_map: nmap,
                    numeric_indices: nidx.into_boxed_slice(),
                    numeric_mask,
                }),
                values: values.into_boxed_slice(),
                pipe: OnceLock::new(),
                ref_safe: full.inner.ref_safe,
            }),
        })
    }

    fn lookup_cidr_v4(&self, ip: u32) -> Option<String> {
        self.trie_walk_v4(ip).map(|(_, n)| {
            let net = if n == 0 {
                0u32
            } else {
                ip & (0xFFFFFFFFu32 << (32 - n))
            };
            format!(
                "{}.{}.{}.{}/{}",
                (net >> 24) & 0xFF,
                (net >> 16) & 0xFF,
                (net >> 8) & 0xFF,
                net & 0xFF,
                n
            )
        })
    }

    fn lookup_cidr_v6(&self, bytes: &[u8; 16]) -> Option<String> {
        self.trie_walk_v6(bytes).map(|(_rid, n)| {
            use std::fmt::Write;
            let mut g = [0u16; 8];
            for i in 0..8 {
                g[i] = ((bytes[2 * i] as u16) << 8) | bytes[2 * i + 1] as u16;
            }
            // 清零主机位（n..128）
            for bit in (n as usize)..128 {
                g[bit >> 4] &= !(0x8000u16 >> (bit & 15));
            }
            // RFC 5952：最长全零段（并列取最左），长度 ≥2 才压缩
            let (mut best_start, mut best_len) = (0, 0);
            let (mut cur_start, mut cur_len) = (0, 0);
            let mut run = false;
            for (i, &hextet) in g.iter().enumerate() {
                if hextet == 0 {
                    if !run {
                        cur_start = i;
                        cur_len = 1;
                        run = true;
                    } else {
                        cur_len += 1;
                    }
                } else {
                    if cur_len > best_len {
                        best_start = cur_start;
                        best_len = cur_len;
                    }
                    run = false;
                }
            }
            if cur_len > best_len {
                best_start = cur_start;
                best_len = cur_len;
            }

            let mut out = String::with_capacity(40);
            if best_len >= 2 {
                for (i, &hextet) in g.iter().enumerate().take(best_start) {
                    if i > 0 {
                        out.push(':');
                    }
                    let _ = write!(out, "{:x}", hextet);
                }
                out.push_str("::");
                let end = best_start + best_len;
                for (i, &hextet) in g.iter().enumerate().skip(end) {
                    if i > end {
                        out.push(':');
                    }
                    let _ = write!(out, "{:x}", hextet);
                }
            } else {
                for (i, &hextet) in g.iter().enumerate() {
                    if i > 0 {
                        out.push(':');
                    }
                    let _ = write!(out, "{:x}", hextet);
                }
            }
            out.push('/');
            let _ = write!(out, "{}", n);
            out
        })
    }

    pub fn lookup_row_id(&self, ip_str: &str) -> u32 {
        let parsed = match parse_ip(ip_str) {
            Some(p) => p,
            None => return 0,
        };
        match parsed {
            ParsedIp::V4(v4) => self.trie_row_v4(v4).unwrap_or(0),
            ParsedIp::V6(b) => self.trie_row_v6(&b).unwrap_or(0),
        }
    }

    pub fn lookup_row_id_ip(&self, ip: impl ToIp) -> u32 {
        let parsed = match ip.to_parsed_ip() {
            Some(p) => p,
            None => return 0,
        };
        match parsed {
            ParsedIp::V4(v4) => self.trie_row_v4(v4).unwrap_or(0),
            ParsedIp::V6(b) => self.trie_row_v6(&b).unwrap_or(0),
        }
    }

    pub fn lookup_row_id_uint(&self, ip: u32) -> u32 {
        if !self.has_v4 {
            return 0;
        }
        self.trie_row_v4(ip).unwrap_or(0)
    }

    pub fn lookup_row_id_v6(&self, ip: u128) -> u32 {
        if !self.has_v6 {
            return 0;
        }
        let b = ip.to_be_bytes();
        self.trie_row_v6(&b).unwrap_or(0)
    }

    pub fn lookup_row_id_bytes(&self, ip_bytes: &[u8]) -> u32 {
        match ip_bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip_bytes);
                if is_ipv4_mapped_v6(&b) {
                    let v4 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                    if !self.has_v4 {
                        return 0;
                    }
                    self.trie_row_v4(v4).unwrap_or(0)
                } else {
                    if !self.has_v6 {
                        return 0;
                    }
                    self.trie_row_v6(&b).unwrap_or(0)
                }
            }
            4 => {
                let v4 = u32::from_be_bytes([ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]]);
                if !self.has_v4 {
                    return 0;
                }
                self.trie_row_v4(v4).unwrap_or(0)
            }
            _ => 0,
        }
    }

    pub fn lookup_ids(&self, row_id: u32) -> Option<RowIds> {
        if row_id == 0 || row_id >= self.row_count as u32 {
            return None;
        }
        let (g, a, u) = self.read_ip_row(row_id);
        Some(RowIds {
            geo_id: g,
            asn_id: a,
            usage_id: u,
        })
    }

    pub fn lookup_cidr(&self, ip_str: &str) -> Option<String> {
        let parsed = parse_ip(ip_str)?;
        match parsed {
            ParsedIp::V4(v4) => self.lookup_cidr_v4(v4),
            ParsedIp::V6(b) => self.lookup_cidr_v6(&b),
        }
    }

    pub fn lookup_cidr_ip(&self, ip: impl ToIp) -> Option<String> {
        let parsed = ip.to_parsed_ip()?;
        match parsed {
            ParsedIp::V4(v4) => self.lookup_cidr_v4(v4),
            ParsedIp::V6(b) => self.lookup_cidr_v6(&b),
        }
    }

    pub fn lookup_cidr_uint(&self, ip: u32) -> Option<String> {
        if !self.has_v4 {
            return None;
        }
        self.lookup_cidr_v4(ip)
    }

    pub fn lookup_cidr_bytes(&self, ip_bytes: &[u8]) -> Option<String> {
        match ip_bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip_bytes);
                if is_ipv4_mapped_v6(&b) {
                    let v4 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                    if !self.has_v4 {
                        return None;
                    }
                    self.lookup_cidr_v4(v4)
                } else {
                    if !self.has_v6 {
                        return None;
                    }
                    self.lookup_cidr_v6(&b)
                }
            }
            4 => {
                let v4 = u32::from_be_bytes([ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]]);
                if !self.has_v4 {
                    return None;
                }
                self.lookup_cidr_v4(v4)
            }
            _ => None,
        }
    }

    pub fn find_str(&self, ip_str: &str) -> String {
        self.find_shared(ip_str)
            .map(|g| g.to_pipe())
            .unwrap_or_default()
    }

    pub fn find_str_ip(&self, ip: impl ToIp) -> String {
        self.find_shared_ip(ip)
            .map(|g| g.to_pipe())
            .unwrap_or_default()
    }

    fn verify_crc_inner(&self) -> bool {
        let stored = safe_read_u32(self.data.as_slice(), 16).unwrap_or(0);
        stored
            == *self
                .canonical_crc
                .get_or_init(|| compute_canonical_crc(self.data.as_slice()))
    }

    /// 主动触碰跳表与节点内存页（按 4096 字节步长），消除冷页在首查时的抖动。
    /// 在 Reload 中于原子替换前调用，确保新快照的页面已预热入 OS Page Cache。
    pub fn warmup(&self) {
        let d = self.data.as_slice();
        if d.is_empty() {
            return;
        }
        const PAGE: usize = 4096;
        let mut touch_sum: u8 = 0;
        if self.has_v4 && self.off_v4_jump > 0 {
            let start = self.off_v4_jump as usize;
            let end = start.saturating_add(65536usize.saturating_mul(4)).min(d.len());
            for p in (start..end).step_by(PAGE) {
                if let Some(&b) = d.get(p) {
                    touch_sum ^= b;
                }
            }
            if self.v4_node_count > 0 && self.off_v4_nodes > 0 {
                let node_size: usize = if self.v4_node_24 { 6 } else { 8 };
                let ns = self.off_v4_nodes as usize;
                let ne = ns
                    .saturating_add((self.v4_node_count as usize).saturating_mul(node_size))
                    .min(d.len());
                for p in (ns..ne).step_by(PAGE) {
                    if let Some(&b) = d.get(p) {
                        touch_sum ^= b;
                    }
                }
            }
        }
        if self.has_v6 && self.off_v6_jump > 0 {
            let start = self.off_v6_jump as usize;
            let end = start
                .saturating_add((1usize << self.v6_jump_bits).saturating_mul(4))
                .min(d.len());
            for p in (start..end).step_by(PAGE) {
                if let Some(&b) = d.get(p) {
                    touch_sum ^= b;
                }
            }
            if self.v6_node_count > 0 && self.off_v6_nodes > 0 {
                let node_size: usize = if self.v6_node_24 { 6 } else { 8 };
                let ns = self.off_v6_nodes as usize;
                let ne = ns
                    .saturating_add((self.v6_node_count as usize).saturating_mul(node_size))
                    .min(d.len());
                for p in (ns..ne).step_by(PAGE) {
                    if let Some(&b) = d.get(p) {
                        touch_sum ^= b;
                    }
                }
            }
        }
        std::hint::black_box(touch_sum);
    }
}

/// Metadata TLV 段解析结果（FORMAT §8.1）。
#[derive(Default)]
struct MetaInfo {
    /// type 1：version_list（可能是逗号分隔的多档次串）
    version_name: String,
    /// type 2：field_names（`|` 分隔）
    field_names: Vec<String>,
    /// type 3：description
    description: String,
    /// type 4：primary_version（单一权威档次名）
    primary_version: String,
    /// type 5：data_month 数据期号 yyyy-MM（v2.4 权威；BuildDate 仅回落）
    data_month: String,
    /// type 6：scope 数据覆盖范围（v2.4 权威；无条目 ""）
    scope: String,
}

fn parse_metadata(d: &[u8], off_meta: u64) -> MetaInfo {
    let mut m = MetaInfo::default();
    if d.get(8).is_none_or(|&f| (f & 4) == 0)
        || off_meta == 0
        || off_meta.checked_add(4).is_none_or(|end| end > d.len() as u64)
    {
        return m;
    }
    let mut pos = off_meta as usize;
    while pos + 4 <= d.len() {
        let t = d[pos];
        let length = safe_read_u16(d, pos + 2).unwrap_or(0) as usize;
        if t == 0 || length == 0 {
            break;
        }
        // 伪造的 TLV 可以声明一个越过 EOF 的长度；直接停止遍历，
        // 不去解码被截断的尾巴。
        if length > d.len() - (pos + 4) {
            break;
        }
        let val = String::from_utf8_lossy(&d[pos + 4..pos + 4 + length]).into_owned();
        match t {
            1 => m.version_name = val,
            2 => {
                let parts: Vec<String> = val.split('|').map(|s| s.to_string()).collect();
                m.field_names = if parts.len() == 1 {
                    val.split(',').map(|s| s.to_string()).collect()
                } else {
                    parts
                };
            }
            3 => m.description = val,
            4 => m.primary_version = val,
            5 => m.data_month = val, // v2.4：数据期号（权威）
            6 => m.scope = val,      // v2.4：数据覆盖范围（权威）
            // 未知 type 按设计跳过（FORMAT §8.1）
            _ => {}
        }
        pos += 4 + length;
    }
    m
}

fn parse_pools(
    d: &[u8],
    group_field_counts: &[usize],
    group_field_native: &[Vec<bool>],
    group_field_names: &[Vec<String>],
    off_pools: u64,
    off_meta: u64,
    off_row_schema: &u64,
    _pool_idx_size: usize,
) -> Result<Vec<Vec<Vec<Arc<str>>>>, QzdbError> {
    let mut local_interner = std::collections::HashSet::<Arc<str>>::new();
    let group_count = group_field_counts.len();
    let mut result = vec![Vec::new(); group_count];
    if off_pools == 0 {
        return Ok(result);
    }
    let pool_end = if off_meta > 0 {
        off_meta as usize
    } else {
        d.len()
    };
    let mut pool_cursor = off_pools as usize;
    for g in 0..group_count {
        let fc = group_field_counts[g];
        let mut group_pools = Vec::with_capacity(fc);
        let natives = &group_field_native[g];
        for f in 0..fc {
            if natives.get(f).copied().unwrap_or(false) {
                group_pools.push(Vec::new());
                continue;
            }
            if pool_cursor + 4 > pool_end {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!("string pool {}/{} header exceeds POOLS section", g, f),
                ));
            }
            let count = ro!(safe_read_u32(d, pool_cursor), "pool_count")? as usize;
            pool_cursor += 4;
            if *off_row_schema > 0 {
                pool_cursor += 4;
            }
            if count > 16_000_000 {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!("string pool {}/{} count {} exceeds limit", g, f, count),
                ));
            }
            if count == 0 {
                group_pools.push(Vec::new());
                continue;
            }
            let table_end = pool_cursor
                .checked_add((count + 1) * 4)
                .ok_or_else(|| err(ErrorCode::Corrupted, format!("string pool {}/{} offset table overflow", g, f)))?;
            if table_end > pool_end {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!("string pool {}/{} offset table exceeds POOLS section", g, f),
                ));
            }
            let string_data_start = table_end;
            let mut offsets = Vec::with_capacity(count + 1);
            for _ in 0..=count {
                offsets.push(ro!(safe_read_u32(d, pool_cursor), "pool_offset")? as usize);
                pool_cursor += 4;
            }
            // 偏移表是累积结构：offsets[i+1] >= offsets[i]，末项为字符串区总字节数。
            // 单调性必须强制校验 —— 仅判断 b <= d.len() 时，伪造表可让每一项都横跨整个
            // section，count 段 × section 长度会放大成 GB 级 String 拷贝（同类构造实测
            // 达 7.2 GB → OOM）。加上 start >= prev_end && end <= tail 后，各段互不重叠
            // 且落在 [0, tail]，总拷贝量必 <= tail <= avail。
            let avail = pool_end.min(d.len()).saturating_sub(string_data_start);
            let tail = offsets[count];
            if tail > avail {
                return Err(err(
                    ErrorCode::Corrupted,
                    format!("string pool {}/{} tail {} exceeds available {}", g, f, tail, avail),
                ));
            }
            let is_usage = group_field_names
                .get(g)
                .and_then(|names| names.get(f))
                .map(|n| normalize_key(n) == "usagetype")
                .unwrap_or(false);
            let mut strings: Vec<Arc<str>> = Vec::with_capacity(count);
            let mut prev_end = 0usize;
            for s in 0..count {
                let start = offsets[s];
                let end = offsets[s + 1];
                if start < prev_end || end < start || end > tail {
                    return Err(err(
                        ErrorCode::Corrupted,
                        format!(
                            "string pool {}/{} invalid offsets[{}]=[{}, {}] (prev={}, tail={})",
                            g, f, s, start, end, prev_end, tail
                        ),
                    ));
                }
                prev_end = end;
                if end == start {
                    strings.push(Arc::from(""));
                    continue;
                }
                let (Some(a), Some(b)) = (
                    string_data_start.checked_add(start),
                    string_data_start.checked_add(end),
                ) else {
                    return Err(err(
                        ErrorCode::Corrupted,
                        format!("string pool {}/{} offset overflow", g, f),
                    ));
                };
                if b > d.len() {
                    return Err(err(
                        ErrorCode::Corrupted,
                        format!("string pool {}/{} string exceeds file", g, f),
                    ));
                }
                let text = String::from_utf8_lossy(&d[a..b]);
                let normalized = if is_usage && text.as_ref() == "Unknown" {
                    ""
                } else {
                    text.as_ref()
                };
                let arc: Arc<str> = match local_interner.get(normalized) {
                    Some(shared) => Arc::clone(shared),
                    None => {
                        let a: Arc<str> = Arc::from(normalized);
                        local_interner.insert(Arc::clone(&a));
                        a
                    }
                };
                strings.push(arc);
            }
            pool_cursor = string_data_start.saturating_add(tail);
            group_pools.push(strings);
        }
        result[g] = group_pools;
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// IP 解析与通用 ToIp Trait
// ---------------------------------------------------------------------------

/// 解析后的 IP 格式内部表示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedIp {
    V4(u32),
    V6([u8; 16]),
}

/// 支持查询的 IP 类型抽象。
///
/// 已实现该 trait 的类型：
/// - `&str`、`str`、`String`、`&String`
/// - `std::net::IpAddr`、`&std::net::IpAddr`
/// - `std::net::Ipv4Addr`、`&std::net::Ipv4Addr`
/// - `std::net::Ipv6Addr`、`&std::net::Ipv6Addr`
/// - `u32` (IPv4 整数)
/// - `u128` (IPv6 整数)
/// - `[u8; 4]`、`&[u8; 4]`、`[u8; 16]`、`&[u8; 16]`、`&[u8]`
pub trait ToIp {
    fn to_parsed_ip(&self) -> Option<ParsedIp>;
}

impl<T: ToIp + ?Sized> ToIp for &T {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        (**self).to_parsed_ip()
    }
}

impl ToIp for str {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        parse_ip(self)
    }
}

impl ToIp for String {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        parse_ip(self.as_str())
    }
}

impl<'a> ToIp for std::borrow::Cow<'a, str> {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        parse_ip(self.as_ref())
    }
}

impl ToIp for Ipv4Addr {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        Some(ParsedIp::V4(u32::from_be_bytes(self.octets())))
    }
}

impl ToIp for Ipv6Addr {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        let b = self.octets();
        if is_ipv4_mapped_v6(&b) {
            Some(ParsedIp::V4(u32::from_be_bytes([
                b[12], b[13], b[14], b[15],
            ])))
        } else {
            Some(ParsedIp::V6(b))
        }
    }
}

impl ToIp for IpAddr {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        match self {
            IpAddr::V4(v4) => v4.to_parsed_ip(),
            IpAddr::V6(v6) => v6.to_parsed_ip(),
        }
    }
}

impl ToIp for u32 {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        Some(ParsedIp::V4(*self))
    }
}

impl ToIp for u128 {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        let b = self.to_be_bytes();
        if is_ipv4_mapped_v6(&b) {
            Some(ParsedIp::V4(u32::from_be_bytes([
                b[12], b[13], b[14], b[15],
            ])))
        } else {
            Some(ParsedIp::V6(b))
        }
    }
}

impl ToIp for [u8; 4] {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        Some(ParsedIp::V4(u32::from_be_bytes(*self)))
    }
}

impl ToIp for [u8; 16] {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        if is_ipv4_mapped_v6(self) {
            Some(ParsedIp::V4(u32::from_be_bytes([
                self[12], self[13], self[14], self[15],
            ])))
        } else {
            Some(ParsedIp::V6(*self))
        }
    }
}

impl ToIp for [u8] {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        match self.len() {
            4 => Some(ParsedIp::V4(u32::from_be_bytes([
                self[0], self[1], self[2], self[3],
            ]))),
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(self);
                if is_ipv4_mapped_v6(&b) {
                    Some(ParsedIp::V4(u32::from_be_bytes([
                        b[12], b[13], b[14], b[15],
                    ])))
                } else {
                    Some(ParsedIp::V6(b))
                }
            }
            _ => None,
        }
    }
}

impl ToIp for Vec<u8> {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        self.as_slice().to_parsed_ip()
    }
}

impl<'a> ToIp for std::borrow::Cow<'a, [u8]> {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        self.as_ref().to_parsed_ip()
    }
}

impl ToIp for Box<str> {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        parse_ip(self.as_ref())
    }
}

impl ToIp for std::sync::Arc<str> {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        parse_ip(self.as_ref())
    }
}

impl ToIp for std::rc::Rc<str> {
    #[inline(always)]
    fn to_parsed_ip(&self) -> Option<ParsedIp> {
        parse_ip(self.as_ref())
    }
}

/// 不可变快照句柄，提供零拷贝零分配查询 API。
#[derive(Clone)]
pub struct Snapshot {
    inner: Arc<SnapshotInner>,
}

impl std::ops::Deref for Snapshot {
    type Target = SnapshotInner;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot").finish()
    }
}

/// 严格 IP 解析（零堆分配）。
///
/// 直接委托 `std::net::IpAddr::from_str`：它已拒绝前导零（`01.2.3.4`）、空白、
/// zone id（`%eth0`）、端口、`1.2.3.4::` 等形态，与此前手写解析器在 610 万条
/// 随机/变异/穷举样本上逐条一致（0 差异）。IPv4-mapped（`::ffff:a.b.c.d`）
/// 折叠为 `V4`，保持原有语义。
fn parse_ip(s: &str) -> Option<ParsedIp> {
    if s.len() > 45 {
        return None;
    }
    Some(match s.parse::<IpAddr>().ok()? {
        IpAddr::V4(a) => ParsedIp::V4(a.to_bits()),
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => ParsedIp::V4(v4.to_bits()),
            None => ParsedIp::V6(a.octets()),
        },
    })
}

// ---------------------------------------------------------------------------
// QzdbReader（公开 API，持有快照、无锁热更新）
// ---------------------------------------------------------------------------

/// QZDB 读取器。内部为不可变快照 + 原子替换：查询无锁只读，reload 线程安全。
///
/// 生命周期由 `Drop` trait 管理：超出作用域时自动释放持有的数据，
/// 无需手动调用 `close()`。如需显式释放可调用 `close()`。
pub struct QzdbReader {
    snap: ArcSwap<SnapshotInner>,
}

impl Drop for QzdbReader {
    fn drop(&mut self) {
        // 确保在 drop 前原子切换到占位快照，释放持有的数据。
        self.close();
    }
}

impl std::fmt::Debug for QzdbReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QzdbReader").finish()
    }
}

impl QzdbReader {
    /// 从文件路径加载（默认 CRC 校验开启）。
    pub fn from_file(path: impl AsRef<Path>) -> Result<QzdbReader, QzdbError> {
        // 文件路径使用只读 mmap（WASM 下自动退化为 Owned）；内存字节入口仍保持拷贝语义。
        let inner = SnapshotInner::from_bytes(DataStorage::from_file(path)?, 0, true)?;
        Ok(QzdbReader {
            snap: ArcSwap::from_pointee(inner),
        })
    }

    /// 从内存字节加载。
    pub fn from_bytes(
        bytes: &[u8],
        group_index: usize,
        verify_crc: bool,
    ) -> Result<QzdbReader, QzdbError> {
        let data = DataStorage::Owned(Arc::new(bytes.to_vec()));
        let inner = SnapshotInner::from_bytes(data, group_index, verify_crc)?;
        Ok(QzdbReader {
            snap: ArcSwap::from_pointee(inner),
        })
    }

    /// 零二次拷贝构造：直接接管调用方已分配的 `Vec<u8>` 所有权（用于 WASM 线性内存接管与 FFI）。
    pub fn from_owned_vec(
        bytes: Vec<u8>,
        group_index: usize,
        verify_crc: bool,
    ) -> Result<QzdbReader, QzdbError> {
        let data = DataStorage::Owned(Arc::new(bytes));
        let inner = SnapshotInner::from_bytes(data, group_index, verify_crc)?;
        Ok(QzdbReader {
            snap: ArcSwap::from_pointee(inner),
        })
    }

    /// 构造 Builder（API_CONTRACT §2）。
    pub fn builder(path: &str) -> Builder {
        Builder::new(path)
    }

    /// 获取当前不可变快照句柄。
    ///
    /// 在批量循环或高频查询中，先获取 `Snapshot` 再调用 `find_ref` 可省去每次查询的
    /// 原子引用计数操作，实现完全零开销遍历。
    #[inline]
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            inner: self.snap.load_full(),
        }
    }

    fn inner(&self) -> Arc<SnapshotInner> {
        self.snap.load_full()
    }

    /// 主动触碰跳表与节点内存页（按 4096 字节步长），消除冷页在首查时的抖动。
    ///
    /// mmap 数据的读取会触发 page fault，本方法提前把常用区段读入内存，避免
    /// 首次查询时的缺页延迟。XOR 累加防止编译器把读取优化为空操作；所有索引
    /// 均经 `.get()` 边界检查（范围已在加载期校验）。
    pub fn warmup(&self) {
        self.snap.load().warmup();
    }

    // ---- 单条查询 ----

    pub fn find(&self, ip_str: &str) -> Option<GeoInfo> {
        let parsed = parse_ip(ip_str)?;
        self.find_parsed(&parsed)
    }

    /// 支持多种 IP 类型的拥有所有权查询（`&str`、`IpAddr`、`Ipv4Addr`、`Ipv6Addr`、`u32` 等）。
    pub fn find_ip(&self, ip: impl ToIp) -> Option<GeoInfo> {
        let parsed = ip.to_parsed_ip()?;
        self.find_parsed(&parsed)
    }

    pub fn find_v4(&self, ip: Ipv4Addr) -> Option<GeoInfo> {
        let snap = self.snap.load();
        self.find_uint_inner(&snap, u32::from_be_bytes(ip.octets()))
    }

    /// 零拷贝查询：返回借用视图 `GeoInfoRef`，字段字符串直接借用自底层数据。
    ///
    /// 支持直接传入 `&str`、`IpAddr`、`Ipv4Addr`、`Ipv6Addr`、`u32` 等。
    pub fn find_ref(&self, ip: impl ToIp) -> Option<GeoInfoRef<'_>> {
        let snap = self.snap.load();
        let parsed = ip.to_parsed_ip()?;
        match parsed {
            ParsedIp::V4(v4) => self.find_uint_ref_inner(&snap, v4),
            ParsedIp::V6(b) => self.find_v6_bytes_ref_inner(&snap, &b),
        }
    }

    /// `find_ref` 的同义方法。
    pub fn find_ref_ip(&self, ip: impl ToIp) -> Option<GeoInfoRef<'_>> {
        self.find_ref(ip)
    }

    pub fn find_ref_v4(&self, ip: u32) -> Option<GeoInfoRef<'_>> {
        let snap = self.snap.load();
        self.find_uint_ref_inner(&snap, ip)
    }

    pub fn find_ref_v6(&self, ip: u128) -> Option<GeoInfoRef<'_>> {
        let snap = self.snap.load();
        if !snap.has_v6 {
            return None;
        }
        let b = ip.to_be_bytes();
        self.find_v6_bytes_ref_inner(&snap, &b)
    }

    pub fn find_ref_bytes(&self, ip_bytes: &[u8]) -> Option<GeoInfoRef<'_>> {
        let snap = self.snap.load();
        match ip_bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip_bytes);
                if is_ipv4_mapped_v6(&b) {
                    let v4 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                    self.find_uint_ref_inner(&snap, v4)
                } else {
                    self.find_v6_bytes_ref_inner(&snap, &b)
                }
            }
            4 => {
                let v4 = u32::from_be_bytes([ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]]);
                self.find_uint_ref_inner(&snap, v4)
            }
            _ => None,
        }
    }

    pub fn find_ref_uint(&self, ip: u32) -> Option<GeoInfoRef<'_>> {
        self.find_ref_v4(ip)
    }

    pub fn find_uint_ref(&self, ip: u32) -> Option<GeoInfoRef<'_>> {
        self.find_ref_v4(ip)
    }

    pub fn find_v6_bytes_ref(&self, bytes: &[u8; 16]) -> Option<GeoInfoRef<'_>> {
        let snap = self.snap.load();
        self.find_v6_bytes_ref_inner(&snap, bytes)
    }

    /// 使用闭包借用视图，在闭包生命周期内直接访问 `GeoInfoRef`。
    pub fn find_ref_with<R>(
        &self,
        ip: impl ToIp,
        f: impl FnOnce(Option<GeoInfoRef<'_>>) -> R,
    ) -> R {
        let snap = self.snap.load();
        let res = snap.find_ref(ip);
        f(res)
    }

    #[inline]
    fn find_uint_ref_inner(&self, snap: &SnapshotInner, ip: u32) -> Option<GeoInfoRef<'_>> {
        snap.find_uint_ref(ip).map(|r| GeoInfoRef {
            inner: r.inner,
            _anchor: std::marker::PhantomData,
        })
    }

    #[inline]
    fn find_v6_bytes_ref_inner(
        &self,
        snap: &SnapshotInner,
        bytes: &[u8; 16],
    ) -> Option<GeoInfoRef<'_>> {
        snap.find_v6_bytes_ref(bytes).map(|r| GeoInfoRef {
            inner: r.inner,
            _anchor: std::marker::PhantomData,
        })
    }

    fn find_parsed(&self, parsed: &ParsedIp) -> Option<GeoInfo> {
        let snap = self.snap.load();
        match parsed {
            ParsedIp::V4(v4) => self.find_uint_inner(&snap, *v4),
            ParsedIp::V6(b) => self.find_v6_bytes_inner(&snap, b),
        }
    }

    fn find_uint_inner(&self, snap: &SnapshotInner, ip: u32) -> Option<GeoInfo> {
        snap.find_uint_inner(ip)
    }

    fn find_uint_shared_inner(&self, snap: &SnapshotInner, ip: u32) -> Option<Arc<GeoInfo>> {
        if !snap.has_v4 {
            return None;
        }
        match snap.trie_row_v4(ip) {
            Some(rid) if rid != 0 => snap.resolve_row_id(rid),
            _ => None,
        }
    }

    pub fn find_uint(&self, ip: u32) -> Option<GeoInfo> {
        let snap = self.snap.load();
        self.find_uint_inner(&snap, ip)
    }

    fn find_v6_bytes_inner(&self, snap: &SnapshotInner, bytes: &[u8; 16]) -> Option<GeoInfo> {
        snap.find_v6_bytes_inner(bytes)
    }

    fn find_v6_bytes_shared_inner(
        &self,
        snap: &SnapshotInner,
        bytes: &[u8; 16],
    ) -> Option<Arc<GeoInfo>> {
        if !snap.has_v6 {
            return None;
        }
        match snap.trie_row_v6(bytes) {
            Some(rid) if rid != 0 => snap.resolve_row_id(rid),
            _ => None,
        }
    }

    pub fn find_v6(&self, ip: u128) -> Option<GeoInfo> {
        let snap = self.snap.load();
        if !snap.has_v6 {
            return None;
        }
        let b = ip.to_be_bytes();
        self.find_v6_bytes_inner(&snap, &b)
    }

    /// 从 4/16 字节查询（16 字节含 IPv4-Mapped 降级）。长度非 4/16 返回 None。
    pub fn find_bytes(&self, ip_bytes: &[u8]) -> Option<GeoInfo> {
        let snap = self.snap.load();
        match ip_bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip_bytes);
                if is_ipv4_mapped_v6(&b) {
                    let v4 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                    self.find_uint_inner(&snap, v4)
                } else {
                    self.find_v6_bytes_inner(&snap, &b)
                }
            }
            4 => {
                let v4 = u32::from_be_bytes([ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]]);
                self.find_uint_inner(&snap, v4)
            }
            _ => None,
        }
    }

    /// 存在性检查：与 `find_*` 完全相同的命中语义（trie 命中且条目可解析），
    /// 但跳过 GeoInfo 解码与克隆——零堆分配、只读热路径。
    ///
    /// 适用防火墙放行/覆盖计数等只需判定有无的场景：单线程约为 `find_uint`
    /// 的 8 倍，多线程线性扩展（`find_uint` 受 clone/drop 限制）。
    /// 与 `find_uint(x).is_some()` 逐查询等价，见 `tests/contains.rs`。
    pub fn contains_uint(&self, ip: u32) -> bool {
        let snap = self.snap.load();
        if !snap.has_v4 {
            return false;
        }
        match snap.trie_row_v4(ip) {
            Some(rid) if rid != 0 => snap.row_resolvable(rid),
            _ => false,
        }
    }

    /// `contains_uint` 的 IPv6 形态（`u128` 主机序）。
    pub fn contains_v6(&self, ip: u128) -> bool {
        let snap = self.snap.load();
        if !snap.has_v6 {
            return false;
        }
        let b = ip.to_be_bytes();
        match snap.trie_row_v6(&b) {
            Some(rid) if rid != 0 => snap.row_resolvable(rid),
            _ => false,
        }
    }

    /// `contains_*` 的字节形态：4 字节按 IPv4、16 字节按 IPv6（含
    /// IPv4-Mapped 降级，与 `find_bytes` 一致）。其他长度返回 false。
    pub fn contains_bytes(&self, ip_bytes: &[u8]) -> bool {
        let snap = self.snap.load();
        match ip_bytes.len() {
            16 => {
                let mut b = [0u8; 16];
                b.copy_from_slice(ip_bytes);
                if is_ipv4_mapped_v6(&b) {
                    if !snap.has_v4 {
                        return false;
                    }
                    let v4 = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
                    match snap.trie_row_v4(v4) {
                        Some(rid) if rid != 0 => snap.row_resolvable(rid),
                        _ => false,
                    }
                } else {
                    if !snap.has_v6 {
                        return false;
                    }
                    match snap.trie_row_v6(&b) {
                        Some(rid) if rid != 0 => snap.row_resolvable(rid),
                        _ => false,
                    }
                }
            }
            4 => {
                if !snap.has_v4 {
                    return false;
                }
                let v4 = u32::from_be_bytes([ip_bytes[0], ip_bytes[1], ip_bytes[2], ip_bytes[3]]);
                match snap.trie_row_v4(v4) {
                    Some(rid) if rid != 0 => snap.row_resolvable(rid),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// 零拷贝共享查询：返回 `Arc<GeoInfo>`，缓存命中路径无任何堆分配
    /// （`find()` 命中后克隆整个 GeoInfo：一次 `Vec` 分配 + 每字段一次原子
    /// 引用计数递增，这是热路径最大的单项分配开销）。`GeoInfo` 全部方法都是 `&self`，
    /// 经 `Deref` 使用与 owned 形态无差别。
    pub fn find_shared(&self, ip_str: &str) -> Option<Arc<GeoInfo>> {
        let parsed = parse_ip(ip_str)?;
        let snap = self.snap.load();
        match &parsed {
            ParsedIp::V4(v4) => self.find_uint_shared_inner(&snap, *v4),
            ParsedIp::V6(b) => self.find_v6_bytes_shared_inner(&snap, b),
        }
    }

    /// 支持多种 IP 类型的 `find_shared` 版本。
    pub fn find_shared_ip(&self, ip: impl ToIp) -> Option<Arc<GeoInfo>> {
        let parsed = ip.to_parsed_ip()?;
        let snap = self.snap.load();
        match parsed {
            ParsedIp::V4(v4) => self.find_uint_shared_inner(&snap, v4),
            ParsedIp::V6(b) => self.find_v6_bytes_shared_inner(&snap, &b),
        }
    }

    /// `find_shared` 的 uint32 直入版本。
    pub fn find_uint_shared(&self, ip: u32) -> Option<Arc<GeoInfo>> {
        let snap = self.snap.load();
        self.find_uint_shared_inner(&snap, ip)
    }

    /// `find_shared` 的 16 字节 IPv6 直入版本。
    pub fn find_v6_shared(&self, ip: u128) -> Option<Arc<GeoInfo>> {
        let snap = self.snap.load();
        if !snap.has_v6 {
            return None;
        }
        let b = ip.to_be_bytes();
        self.find_v6_bytes_shared_inner(&snap, &b)
    }

    /// 字段投影查询；fields 为空等价于 find。
    pub fn find_fields(&self, ip_str: &str, fields: &[&str]) -> Option<GeoInfo> {
        if fields.is_empty() {
            return self.find(ip_str);
        }
        self.find_parsed_fields(&parse_ip(ip_str)?, fields)
    }

    fn find_parsed_fields(&self, parsed: &ParsedIp, fields: &[&str]) -> Option<GeoInfo> {
        let snap = self.snap.load();
        let row_id = match parsed {
            ParsedIp::V4(v4) => snap.trie_row_v4(*v4).unwrap_or(0),
            ParsedIp::V6(bytes) => snap.trie_row_v6(bytes).unwrap_or(0),
        };
        if row_id == 0 {
            return None;
        }
        snap.resolve_fields(row_id, fields)
    }

    /// 返回 `to_pipe()` 字符串；未命中/非法返回 ""。
    /// 走 find_shared（Arc 缓存命中零克隆）+ GeoInfo 内预编码 pipe，
    /// 全程免逐字段 String 克隆；与 owned 路径逐字节一致（zero_copy_ref 测试守卫）。
    pub fn find_str(&self, ip_str: &str) -> String {
        self.find_shared(ip_str)
            .map(|g| g.to_pipe())
            .unwrap_or_default()
    }

    /// 支持多种 IP 类型的 `find_str`。
    pub fn find_str_ip(&self, ip: impl ToIp) -> String {
        self.find_shared_ip(ip)
            .map(|g| g.to_pipe())
            .unwrap_or_default()
    }

    // ---- 低级行号 ----

    pub fn lookup_row_id(&self, ip_str: &str) -> u32 {
        self.snap.load().lookup_row_id(ip_str)
    }

    pub fn lookup_row_id_ip(&self, ip: impl ToIp) -> u32 {
        self.snap.load().lookup_row_id_ip(ip)
    }

    pub fn lookup_row_id_uint(&self, ip: u32) -> u32 {
        self.snap.load().lookup_row_id_uint(ip)
    }

    pub fn lookup_row_id_v6(&self, ip: u128) -> u32 {
        self.snap.load().lookup_row_id_v6(ip)
    }

    pub fn lookup_row_id_bytes(&self, ip_bytes: &[u8]) -> u32 {
        self.snap.load().lookup_row_id_bytes(ip_bytes)
    }

    /// 返回 (geo_id, asn_id, usage_id)；越界返回 None。
    pub fn lookup_ids(&self, row_id: u32) -> Option<RowIds> {
        self.snap.load().lookup_ids(row_id)
    }

    // ---- CIDR 反查 ----

    pub fn lookup_cidr(&self, ip_str: &str) -> Option<String> {
        self.snap.load().lookup_cidr(ip_str)
    }

    pub fn lookup_cidr_ip(&self, ip: impl ToIp) -> Option<String> {
        self.snap.load().lookup_cidr_ip(ip)
    }

    pub fn lookup_cidr_uint(&self, ip: u32) -> Option<String> {
        self.snap.load().lookup_cidr_uint(ip)
    }

    pub fn lookup_cidr_bytes(&self, ip_bytes: &[u8]) -> Option<String> {
        self.snap.load().lookup_cidr_bytes(ip_bytes)
    }

    // ---- 批量 / 流式 ----

    /// 单字段查询：跳过整条 GeoEntry 解码与 GeoInfo 构造。
    ///
    /// 字符串池字段返回 `FieldVal::Arc`（`Arc<str>` 计数递增，零堆分配）；
    /// 原生数值字段返回 `FieldVal::Inline`（32 字节栈内联，零堆分配）。
    /// 未命中 / 非法 IP / 未知字段均返回 `None`（与 `find` 的未命中语义一致）。
    pub fn find_field(&self, ip: impl ToIp, field: &str) -> Option<FieldVal<'static>> {
        self.snap.load().find_field(ip, field)
    }

    /// 按预解析下标单字段查询（配合 [`QzdbReader::field_index`] 进热循环）。
    pub fn find_field_by_index(
        &self,
        ip: impl ToIp,
        field_index: usize,
    ) -> Option<FieldVal<'static>> {
        self.snap.load().find_field_by_index(ip, field_index)
    }

    /// 字段名 → 文件内下标（归一化匹配，零堆分配）；未知字段返回 None。
    pub fn field_index(&self, name: &str) -> Option<usize> {
        self.snap.load().field_index(name)
    }

    /// 批量查询。连续同 rowId（日志/WAF 流量按 /24 聚集）直接复用上一条
    /// `GeoInfo`（`Clone` = 一次 `Arc` 计数递增，零堆分配），跳过选维与解码缓存探查。
    pub fn find_batch(&self, ips: &[&str]) -> Vec<BatchResult> {
        let snap = self.snapshot();
        let mut out = Vec::with_capacity(ips.len());
        let mut last_rid = 0u32;
        let mut last_info: Option<GeoInfo> = None;
        for ip in ips {
            let ip_str = (*ip).to_string();
            let parsed = match parse_ip(ip) {
                Some(parsed) => parsed,
                None => {
                    last_rid = 0;
                    last_info = None;
                    out.push(BatchResult {
                        ip: ip_str,
                        geo_info: None,
                        error: Some(format!("invalid IP address: {:?}", ip)),
                    });
                    continue;
                }
            };
            let rid = snap.parsed_row_id(&parsed);
            let info = if rid != 0 && rid == last_rid {
                last_info.clone()
            } else {
                let info = snap.resolve_parsed(&parsed);
                last_rid = rid;
                last_info = info.clone();
                info
            };
            out.push(BatchResult { ip: ip_str, geo_info: info, error: None });
        }
        out
    }

    /// 批量投影查询（同一 `fields` 过滤，因此连续同 rowId 也可整体复用）。
    pub fn find_batch_fields(&self, ips: &[&str], fields: &[&str]) -> Vec<BatchResult> {
        if fields.is_empty() {
            return self.find_batch(ips);
        }
        let snap = self.snapshot();
        let mut out = Vec::with_capacity(ips.len());
        let mut last_rid = 0u32;
        let mut last_info: Option<GeoInfo> = None;
        for ip in ips {
            let ip_str = (*ip).to_string();
            let parsed = match parse_ip(ip) {
                Some(parsed) => parsed,
                None => {
                    last_rid = 0;
                    last_info = None;
                    out.push(BatchResult {
                        ip: ip_str,
                        geo_info: None,
                        error: Some(format!("invalid IP address: {:?}", ip)),
                    });
                    continue;
                }
            };
            let rid = snap.parsed_row_id(&parsed);
            let info = if rid != 0 && rid == last_rid {
                last_info.clone()
            } else {
                let info = if rid == 0 {
                    None
                } else {
                    snap.resolve_fields(rid, fields)
                };
                last_rid = rid;
                last_info = info.clone();
                info
            };
            out.push(BatchResult { ip: ip_str, geo_info: info, error: None });
        }
        out
    }

    /// 流式查询：惰性迭代，内存恒定（不累积结果）。
    pub fn find_stream<'a>(&'a self, ips: &'a [&'a str]) -> impl Iterator<Item = BatchResult> + 'a {
        ips.iter().map(move |ip| self.batch_one(ip))
    }

    fn batch_one(&self, ip: &str) -> BatchResult {
        let ip_str = ip.to_string();
        // 契约 §4：批量路径必须保留「命中 / 未命中 / 非法 IP」三态，
        // 非法 IP 不得被归并到未命中（调用方据此审计输入质量）。
        // 只解析一次，复用 parsed 走 find_parsed，
        // 避免「判空 parse_ip + find 内再 parse_ip」的双重解析。
        let parsed = match parse_ip(ip) {
            Some(parsed) => parsed,
            None => {
                return BatchResult {
                    ip: ip_str,
                    geo_info: None,
                    error: Some(format!("invalid IP address: {:?}", ip)),
                };
            }
        };
        match self.find_parsed(&parsed) {
            Some(g) => BatchResult {
                ip: ip_str,
                geo_info: Some(g),
                error: None,
            },
            None => BatchResult {
                ip: ip_str,
                geo_info: None,
                error: None,
            },
        }
    }


    // ---- 元信息自省 ----

    pub fn get_version(&self) -> String {
        self.inner().version.clone()
    }
    pub fn get_data_month(&self) -> String {
        self.inner().data_month.clone()
    }
    pub fn get_edition(&self) -> String {
        self.inner().edition.clone()
    }
    /// Header.VersionMask 原值（offset 6，u16 LE）。one-hot：
    /// bit0=std bit1=asn bit2=pro bit3=max bit4=ult。
    pub fn get_version_mask(&self) -> u16 {
        self.inner().version_mask
    }
    /// `get_edition()` 的判定依据：version_mask / metadata / inferred / unknown。
    pub fn get_edition_source(&self) -> String {
        self.inner().edition_source.to_string()
    }
    /// `get_field_names()` 的来源：metadata / edition / synthetic。
    pub fn get_field_names_source(&self) -> String {
        self.inner().field_names_source.to_string()
    }
    /// 返回 Metadata 中的 scope；旧数据库没有该字段时为空字符串。
    pub fn get_scope(&self) -> String {
        self.inner().scope.clone()
    }
    pub fn get_build_time(&self) -> String {
        self.inner().build_time.clone()
    }
    pub fn get_description(&self) -> String {
        self.inner().description.clone()
    }
    /// CRC32 十六进制 8 位小写。
    pub fn get_file_hash(&self) -> String {
        format!(
            "{:08x}",
            self.inner()
                .canonical_crc
                .get_or_init(|| compute_canonical_crc(self.inner().data.as_slice()))
        )
    }
    pub fn get_field_names(&self) -> Vec<String> {
        self.inner().schema.field_names.to_vec()
    }
    pub fn has_field(&self, name: &str) -> bool {
        self.inner().schema.norm_map.contains_key(&normalize_key(name))
    }
    pub fn verify_crc(&self) -> bool {
        self.inner().verify_crc_inner()
    }
    pub fn get_group_count(&self) -> usize {
        self.inner().group_field_counts.len()
    }
    pub fn get_pool_count(&self) -> usize {
        self.inner().pool_count
    }

    // ---- 热更新（原子替换，强制 CRC；失败旧快照继续服务） ----

    pub fn reload(&self, path: impl AsRef<Path>) -> Result<(), QzdbError> {
        let group_index = self.inner().group_index;
        let new_inner =
            SnapshotInner::from_bytes(DataStorage::from_file(path)?, group_index, true)?;
        new_inner.warmup();
        self.snap.store(Arc::new(new_inner));
        Ok(())
    }

    pub fn reload_bytes(&self, bytes: &[u8]) -> Result<(), QzdbError> {
        let group_index = self.inner().group_index;
        let new_inner = SnapshotInner::from_bytes(
            DataStorage::Owned(Arc::new(bytes.to_vec())),
            group_index,
            true,
        )?;
        new_inner.warmup();
        self.snap.store(Arc::new(new_inner));
        Ok(())
    }

    /// 零二次拷贝原子热更新：直接接管调用方传入的 `Vec<u8>` 缓冲区。
    pub fn reload_owned_vec(&self, bytes: Vec<u8>) -> Result<(), QzdbError> {
        let group_index = self.inner().group_index;
        let new_inner = SnapshotInner::from_bytes(
            DataStorage::Owned(Arc::new(bytes)),
            group_index,
            true,
        )?;
        new_inner.warmup();
        self.snap.store(Arc::new(new_inner));
        Ok(())
    }

    /// 关闭：丢弃快照引用，替换为占位空快照。之后再查询会安全返回 None（不 UAF）。
    pub fn close(&self) {
        self.snap.store(empty_snapshot_arc());
    }
}

/// 占位空快照（close 后使用），所有查询安全失败。
fn empty_snapshot() -> SnapshotInner {
    // 构造一个最小合法（但无数据）的快照；查询在 has_v4/has_v6=false 时直接返回 None。
    let data = DataStorage::Owned(Arc::new(vec![0u8; 192]));
    SnapshotInner {
        data,
        group_index: 0,
        _flags: 0,
        has_v4: false,
        has_v6: false,
        v4_node_24: false,
        v6_node_24: false,
        v6_jump_bits: 16,
        pool_count: 0,
        _pool_idx_size: 2,
        _geo_count: 0,
        row_count: 0,
        v4_node_count: 0,
        v6_node_count: 0,
        ip_row_size: 1,
        row_geo_width: 3,
        row_asn_width: 3,
        row_usage_width: 0,
        row_geo_offset: 0,
        row_asn_offset: 3,
        row_usage_offset: 6,
        off_v4_jump: 0,
        off_v4_nodes: 0,
        off_v6_jump: 0,
        off_v6_nodes: 0,
        off_ip_row: 0,
        off_geo_entries: 0,
        _off_pools: 0,
        _off_meta: 0,
        off_row_schema: 0,
        _off_group_schema: 0,
        group_field_counts: vec![0],
        group_entry_counts: vec![0],
        group_dim_masks: vec![0],
        group_entry_offsets: vec![0],
        group_strides: vec![0],
        group_field_widths: vec![vec![]],
        group_field_offsets: vec![vec![]],
        group_field_native: vec![vec![]],
        group_field_native_type: vec![vec![]],
        pools: vec![vec![]],
        schema: GeoSchema::new(Vec::new()),
        version: String::new(),
        description: String::new(),
        data_month: String::new(),
        build_time: String::new(),
        scope: String::new(),
        edition: String::new(),
        version_mask: 0,
        edition_source: EDITION_SOURCE_UNKNOWN,
        field_names_source: FIELD_NAMES_SOURCE_SYNTHETIC,
        canonical_crc: OnceLock::new(),
        entry_flags: OnceLock::new(),
        generation: next_geo_gen(),
    }
}

// 用 OnceLock 持有空快照（close 后复用同一份）。
static EMPTY_SNAPSHOT_HOLDER: OnceLock<Arc<SnapshotInner>> = OnceLock::new();
fn empty_snapshot_arc() -> Arc<SnapshotInner> {
    EMPTY_SNAPSHOT_HOLDER
        .get_or_init(|| Arc::new(empty_snapshot()))
        .clone()
}

// ---------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------

/// 加载构造器（API_CONTRACT §2）。
pub struct Builder {
    path: Option<String>,
    bytes: Option<Vec<u8>>,
    group_index: usize,
    verify_crc: bool,
}

impl Builder {
    pub fn new(path: &str) -> Self {
        Builder {
            path: Some(path.to_string()),
            bytes: None,
            group_index: 0,
            verify_crc: true,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Self {
        Builder {
            path: None,
            bytes: Some(bytes.to_vec()),
            group_index: 0,
            verify_crc: true,
        }
    }

    /// 零二次拷贝构造器：直接接管调用方已分配的 `Vec<u8>` 所有权。
    pub fn from_owned_vec(bytes: Vec<u8>) -> Self {
        Builder {
            path: None,
            bytes: Some(bytes),
            group_index: 0,
            verify_crc: true,
        }
    }

    pub fn group_index(mut self, g: usize) -> Self {
        self.group_index = g;
        self
    }

    pub fn verify_crc(mut self, b: bool) -> Self {
        self.verify_crc = b;
        self
    }

    pub fn build(self) -> Result<QzdbReader, QzdbError> {
        let data = match (self.path, self.bytes) {
            (Some(p), _) => DataStorage::from_file(&p)?,
            (None, Some(b)) => DataStorage::Owned(Arc::new(b)),
            (None, None) => {
                return Err(err(ErrorCode::InvalidParam, "no path or bytes provided"));
            }
        };
        let inner = SnapshotInner::from_bytes(data, self.group_index, self.verify_crc)?;
        Ok(QzdbReader {
            snap: ArcSwap::from_pointee(inner),
        })
    }
}

// ---------------------------------------------------------------------------
// QzdbRegistry（多库注册表）
// ---------------------------------------------------------------------------

/// 多数据库注册表：按名称持有多个 [`QzdbReader`]，查询时按优先级返回首个命中。
pub struct QzdbRegistry {
    readers: HashMap<String, QzdbReader>,
    order: Vec<String>,
}

impl QzdbRegistry {
    pub fn new() -> Self {
        QzdbRegistry {
            readers: HashMap::new(),
            order: Vec::new(),
        }
    }

    pub fn register(&mut self, name: &str, reader: QzdbReader) {
        if !self.readers.contains_key(name) {
            self.order.push(name.to_string());
        }
        self.readers.insert(name.to_string(), reader);
    }

    pub fn get(&self, name: &str) -> Option<&QzdbReader> {
        self.readers.get(name)
    }

    /// 按注册顺序返回首个命中（非 None）；全未命中返回 None。
    pub fn find(&self, ip: &str) -> Option<GeoInfo> {
        self.find_ip(ip)
    }

    /// 支持多种 IP 类型的注册表查询。
    pub fn find_ip(&self, ip: impl ToIp) -> Option<GeoInfo> {
        let parsed = ip.to_parsed_ip()?;
        for name in &self.order {
            if let Some(r) = self.readers.get(name) {
                if let Some(g) = r.find_parsed(&parsed) {
                    return Some(g);
                }
            }
        }
        None
    }

    /// 零拷贝查询：按注册顺序返回首个命中的 `GeoInfoRef`。
    pub fn find_ref(&self, ip: impl ToIp) -> Option<GeoInfoRef<'_>> {
        let parsed = ip.to_parsed_ip()?;
        for name in &self.order {
            if let Some(r) = self.readers.get(name) {
                let snap = r.snap.load();
                let hit = match parsed {
                    ParsedIp::V4(v4) => r.find_uint_ref_inner(&snap, v4),
                    ParsedIp::V6(b) => r.find_v6_bytes_ref_inner(&snap, &b),
                };
                if hit.is_some() {
                    return hit;
                }
            }
        }
        None
    }

    pub fn find_str(&self, ip: &str) -> String {
        self.find(ip).map(|g| g.to_pipe()).unwrap_or_default()
    }

    pub fn find_str_ip(&self, ip: impl ToIp) -> String {
        self.find_ip(ip).map(|g| g.to_pipe()).unwrap_or_default()
    }
}

impl Default for QzdbRegistry {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// ChainedReader（多库链式合并）
// ---------------------------------------------------------------------------

/// 多库链式合并模式（API_CONTRACT §9.3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainMode {
    /// 依次查询，返回首个命中的结果。
    Fallback,
    /// 合并所有命中；空缺字段由后库补充（先库优先）。
    Merge,
    /// 合并所有命中；后库的非空值覆盖先库。
    MergeOverride,
}

/// 多库链式合并：按优先级串联多个 [`QzdbReader`]。
pub struct ChainedReader {
    readers: Vec<QzdbReader>,
    mode: ChainMode,
}

impl ChainedReader {
    pub fn new() -> Self {
        ChainedReader {
            readers: Vec::new(),
            mode: ChainMode::Fallback,
        }
    }

    /// 设置合并模式（默认 Fallback）。
    pub fn mode(mut self, mode: ChainMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn push(&mut self, reader: QzdbReader) {
        self.readers.push(reader);
    }

    pub fn find(&self, ip: &str) -> Option<GeoInfo> {
        self.find_ip(ip)
    }

    pub fn find_ip(&self, ip: impl ToIp) -> Option<GeoInfo> {
        let parsed = ip.to_parsed_ip()?;
        match self.mode {
            ChainMode::Fallback => {
                for r in &self.readers {
                    if let Some(g) = r.find_parsed(&parsed) {
                        return Some(g);
                    }
                }
                None
            }
            ChainMode::Merge | ChainMode::MergeOverride => {
                let mut merged: Option<GeoInfo> = None;
                for r in &self.readers {
                    if let Some(g) = r.find_parsed(&parsed) {
                        merged = Some(match &merged {
                            None => g,
                            Some(base) => merge_geo(base, &g, self.mode),
                        });
                    }
                }
                merged
            }
        }
    }

    /// 零拷贝查询（仅 Fallback 模式）。
    ///
    /// # Panics
    /// Merge / MergeOverride 模式下调用即 panic：跨库合并需要所有权拼接，
    /// 无法零拷贝；静默返回 `None` 会被调用方误判为"IP 未命中"
    /// （API_CONTRACT §二.4）。请改用 `find()`。
    pub fn find_ref(&self, ip: impl ToIp) -> Option<GeoInfoRef<'_>> {
        assert!(
            self.mode == ChainMode::Fallback,
            "ChainedReader::find_ref is only supported in Fallback mode (got {:?}); use find() instead",
            self.mode
        );
        let parsed = ip.to_parsed_ip()?;
        for r in &self.readers {
            let snap = r.snap.load();
            let hit = match parsed {
                ParsedIp::V4(v4) => r.find_uint_ref_inner(&snap, v4),
                ParsedIp::V6(b) => r.find_v6_bytes_ref_inner(&snap, &b),
            };
            if hit.is_some() {
                return hit;
            }
        }
        None
    }

    pub fn find_str(&self, ip: &str) -> String {
        self.find(ip).map(|g| g.to_pipe()).unwrap_or_default()
    }

    pub fn find_str_ip(&self, ip: impl ToIp) -> String {
        self.find_ip(ip).map(|g| g.to_pipe()).unwrap_or_default()
    }
}

impl Default for ChainedReader {
    fn default() -> Self {
        Self::new()
    }
}

/// 合并两个 GeoInfo：Merge 模式下空缺补充，MergeOverride 模式下非空覆盖。
///
/// 合并模式元信息通过 `Arc<GeoSchema>` 管理（随 `GeoInfo` 释放自动回收，零 `Box::leak`）；
/// 当两侧共享同一 schema（如相同档次双库合并）时直接复用 `Arc::clone`，零元信息分配。
fn merge_geo(base: &GeoInfo, overlay: &GeoInfo, mode: ChainMode) -> GeoInfo {
    let non_empty =
        |value: Option<&FieldVal<'static>>| value.filter(|v| !v.as_str().is_empty()).cloned();

    if Arc::ptr_eq(&base.inner.schema, &overlay.inner.schema)
        || base.inner.schema.field_names == overlay.inner.schema.field_names
    {
        let len = base.inner.schema.field_names.len();
        let mut values = Vec::with_capacity(len);
        for i in 0..len {
            let base_value = base.inner.values.get(i);
            let overlay_value = overlay.inner.values.get(i);
            let merged_value = match mode {
                ChainMode::Merge => non_empty(base_value).or_else(|| non_empty(overlay_value)),
                ChainMode::MergeOverride => {
                    non_empty(overlay_value).or_else(|| non_empty(base_value))
                }
                ChainMode::Fallback => unreachable!(),
            }
            .unwrap_or(FieldVal::EMPTY);
            values.push(merged_value);
        }
        return GeoInfo {
            inner: Arc::new(GeoData {
                schema: Arc::clone(&base.inner.schema),
                values: values.into_boxed_slice(),
                pipe: OnceLock::new(),
                ref_safe: base.inner.ref_safe && overlay.inner.ref_safe,
            }),
        };
    }

    let mut names = Vec::with_capacity(base.field_names().len() + overlay.field_names().len());
    let mut seen: HashMap<String, ()> =
        HashMap::with_capacity(base.field_names().len() + overlay.field_names().len());
    for source in [base.field_names(), overlay.field_names()] {
        for name in source.iter() {
            if seen.insert(normalize_key(name), ()).is_none() {
                names.push(name.clone());
            }
        }
    }
    let mut values = Vec::with_capacity(names.len());
    let mut norm_map = HashMap::with_capacity(names.len());
    let mut numeric_indices = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let key = normalize_key(name);
        let base_value = base
            .inner
            .schema
            .norm_map
            .get(&key)
            .and_then(|&i| base.inner.values.get(i));
        let overlay_value = overlay
            .inner
            .schema
            .norm_map
            .get(&key)
            .and_then(|&i| overlay.inner.values.get(i));
        let merged_value = match mode {
            ChainMode::Merge => non_empty(base_value).or_else(|| non_empty(overlay_value)),
            ChainMode::MergeOverride => non_empty(overlay_value).or_else(|| non_empty(base_value)),
            ChainMode::Fallback => unreachable!(),
        }
        .unwrap_or(FieldVal::EMPTY);
        norm_map.insert(key, index);
        if is_numeric_field_name(name) {
            numeric_indices.push(index);
        }
        values.push(merged_value);
    }
    let numeric_mask = build_numeric_mask(&numeric_indices);
    GeoInfo {
        inner: Arc::new(GeoData {
            schema: Arc::new(GeoSchema {
                field_names: names.into_boxed_slice(),
                norm_map,
                numeric_indices: numeric_indices.into_boxed_slice(),
                numeric_mask,
            }),
            values: values.into_boxed_slice(),
            pipe: OnceLock::new(),
            ref_safe: base.inner.ref_safe && overlay.inner.ref_safe,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_numeric_mask, entry_off_of, fmt_native_float, fmt_native_float_buf, fmt_uint_buf,
        is_json_number, merge_geo, norm_key_buf, normalize_key, normalized_eq, parse_ip,
        parse_metadata, read_arr, safe_read_uint_width, ChainMode, FieldVal, GeoInfo, GeoInfoRef,
        InlineBuf, MAX_GEO_FIELDS,
    };
    use std::sync::Arc;

    fn test_geo(names: &[&str], values: &[&str]) -> GeoInfo {
        let field_names: Vec<String> = names.iter().map(|name| (*name).to_string()).collect();
        let values: Vec<FieldVal<'static>> = values
            .iter()
            .map(|value| FieldVal::Arc(Arc::from(*value)))
            .collect();
        GeoInfo {
            inner: Arc::new(super::GeoData {
                schema: super::GeoSchema::new(field_names),
                values: values.into_boxed_slice(),
                pipe: std::sync::OnceLock::new(),
                ref_safe: true,
            }),
        }
    }

    #[test]
    fn t_fmt_native_float_whole_number() {
        assert_eq!(fmt_native_float(116.0), "116");
        assert_eq!(fmt_native_float(0.0), "0");
        assert_eq!(fmt_native_float(-39.0), "-39");
    }

    #[test]
    fn t_fmt_native_float_with_decimals() {
        assert_eq!(fmt_native_float(116.4), "116.400000");
        assert_eq!(fmt_native_float(43.864010), "43.864010");
        assert_eq!(fmt_native_float(0.001), "0.001000");
    }

    #[test]
    fn t_fmt_native_float_nan_inf() {
        assert_eq!(fmt_native_float(f64::NAN), "");
        assert_eq!(fmt_native_float(f64::INFINITY), "");
        assert_eq!(fmt_native_float(f64::NEG_INFINITY), "");
    }

    /// FORMAT §10.5 统一契约边界（P0-2）：与 python/test_native_float.py、
    /// nodejs/native_float_test.js、go native_float_test.go 用例逐字同源。
    #[test]
    fn t_fmt_native_float_boundaries() {
        // 负零归一
        assert_eq!(fmt_native_float(-0.0), "0");
        // 非整数固定 6 位（负数）
        assert_eq!(fmt_native_float(-3.5), "-3.500000");
        // 旧实现阈值 1e16 曾把 ≥1e16 的整值走 {:.6} 分支输出 ".000000"——回归守卫
        assert_eq!(fmt_native_float(1e16), "10000000000000000");
        assert_eq!(fmt_native_float(9.2e18), "9200000000000000000");
        // < 2^63 的最大可表示偶数整值（仍走 i64 路径）
        assert_eq!(
            fmt_native_float(9223372036854774784.0),
            "9223372036854774784"
        );
        // 恰为 ±2^63：i64 cast 饱和会得到错误结果，必须走 {:.0} 定点分支
        assert_eq!(
            fmt_native_float(9223372036854775808.0),
            "9223372036854775808"
        );
        assert_eq!(
            fmt_native_float(-9223372036854775808.0),
            "-9223372036854775808"
        );
        // > 2^63 定点整数位
        assert_eq!(fmt_native_float(1e20), "100000000000000000000");
        // double(1e300) 精确十进制展开（str(int(1e300)) 导出，非被测函数生成）
        const E300: &str = "1000000000000000052504760255204420248704468581108159154915854115511802457988908195786371375080447864043704443832883878176942523235360430575644792184786706982848387200926575803737830233794788090059368953234970799945081119038967640880074652742780142494579258788820056842838115669472196386865459400540160";
        assert_eq!(fmt_native_float(1e300), E300);
        assert_eq!(fmt_native_float(-1e300), format!("-{}", E300));
    }

    /// InlineBuf 不变量（与 `FieldVal::Inline(InlineBuf)` 变更配套）：
    /// 构造器私有，外部无法构造非法 (buf, len)；此处（同 crate）直接验证
    /// crate 内构造路径的 as_str() 恒正确（含满 32 字节边界）。
    #[test]
    fn t_inline_buf_keeps_ascii_invariant() {
        let mut buf = [0u8; 32];
        buf[..5].copy_from_slice(b"valid");
        assert_eq!(InlineBuf::new(buf, 5).as_str(), "valid");
        assert_eq!(FieldVal::Inline(InlineBuf::new(buf, 5)).as_str(), "valid");
        // 满 32 字节：NUL 填充仍为合法 UTF-8（先绑定再借用，避免 E0716）
        let full_buf = InlineBuf::new(buf, 32);
        let full = full_buf.as_str();
        assert_eq!(full.len(), 32);
        assert!(full.starts_with("valid"));
    }

    /// IP 解析严格性契约（缺陷审计 + 回归守卫）：
    /// 行 1-3 为修复目标——嵌入 IPv4 落在左侧分组、`::` 右侧为空（如 `1.2.3.4::`、
    /// `0.0.0.0::`、`2001:db8:1.2.3.4::`），Go netip.ParseAddr 与 Go SDK 均拒绝；
    /// 行 4-10 为既有不变量，必须保持不变（v4-mapped 降级、zone、双 gap 等）。
    #[test]
    fn t_parse_ip_strictness_contract() {
        let accept = [
            "::1.2.3.4",
            "2001:db8::1.2.3.4",
            "1::2.3.4.5",
            "114.114.114.114",
            "::ffff:7272:7272",
        ];
        let reject = [
            "0.0.0.0::",
            "1.2.3.4::",
            "2001:db8:1.2.3.4::",
            "fe80::1%eth0",
            "1::2::3",
        ];
        for s in accept {
            assert!(parse_ip(s).is_some(), "expected ACCEPT: {}", s);
        }
        for s in reject {
            assert!(parse_ip(s).is_none(), "expected REJECT: {}", s);
        }
    }

    #[test]
    fn t_uint_width_boundaries() {
        assert_eq!(safe_read_uint_width(&[42], 0, 0), 0);
        assert_eq!(
            safe_read_uint_width(&[0x04, 0x03, 0x02, 0x01], 0, 4),
            0x0102_0304
        );
    }

    #[test]
    fn t_json_number_grammar_is_strict() {
        for value in ["0", "-0", "12", "-12", "1.5", "1e300", "1E+300", "1e-300"] {
            assert!(is_json_number(value), "expected ACCEPT: {value}");
        }
        for value in [
            "+1", ".5", "1.", "01", "-.5", "1e", "1e+", "1e+300x", "--1", "1.2.3", "NaN",
            "Infinity",
        ] {
            assert!(!is_json_number(value), "expected REJECT: {value}");
        }
    }

    #[test]
    fn t_long_normalized_name_falls_back_without_changing_semantics() {
        let name = format!("A{}", "B".repeat(64));
        let normalized = super::normalize_key(&name);
        assert_eq!(norm_key_buf(&name), normalized);
        let view = GeoInfoRef {
            inner: Arc::new(super::GeoData {
                schema: super::GeoSchema::new(vec![name.clone()]),
                values: vec![FieldVal::Borrowed("ok")].into_boxed_slice(),
                pipe: std::sync::OnceLock::new(),
                ref_safe: true,
            }),
            _anchor: std::marker::PhantomData,
        };
        assert_eq!(view.get(&name), "ok");
        assert_eq!(view.get(&name.to_ascii_uppercase()), "ok");
    }

    #[test]
    fn t_numeric_mask_and_projection_metadata_cover_field_64() {
        let indices: Vec<usize> = (0..MAX_GEO_FIELDS).collect();
        assert_eq!(build_numeric_mask(&indices), u64::MAX);

        let mut field_names: Vec<String> = (0..MAX_GEO_FIELDS)
            .map(|index| format!("field_{index}"))
            .collect();
        field_names[MAX_GEO_FIELDS - 1] = "geo_id".to_string();
        let mut values = vec![FieldVal::EMPTY; MAX_GEO_FIELDS];
        values[MAX_GEO_FIELDS - 1] = FieldVal::Borrowed("42");
        let view = GeoInfoRef {
            inner: Arc::new(super::GeoData {
                schema: super::GeoSchema::new(field_names),
                values: values.into_boxed_slice(),
                pipe: std::sync::OnceLock::new(),
                ref_safe: true,
            }),
            _anchor: std::marker::PhantomData,
        };

        assert!(view.to_json().contains("\"geo_id\":42"));
        let owned = view.to_geo_info();
        assert_eq!(owned.numeric_indices(), &[MAX_GEO_FIELDS - 1]);
        assert!(owned.to_json().contains("\"geo_id\":42"));
    }

    #[test]
    fn t_merge_uses_schema_union_and_rebuilds_indexes() {
        let base = test_geo(&["country", "city", "geo_id"], &["中国", "", "42"]);
        let overlay = test_geo(&["city", "as_name", "longitude"], &["上海", "AS", "121.5"]);
        let merged = merge_geo(&base, &overlay, ChainMode::Merge);

        assert_eq!(
            merged.field_names(),
            ["country", "city", "geo_id", "as_name", "longitude"]
        );
        assert_eq!(merged.to_pipe(), "中国|上海|42|AS|121.5");
        assert_eq!(merged.get("GEO_ID"), "42");
        assert_eq!(merged.geo_id(), Some(42));
        assert!(merged.to_json().contains("\"geo_id\":42"));
        assert!(merged.to_json().contains("\"longitude\":121.5"));
    }

    #[test]
    fn t_merge_override_uses_nonempty_overlay_without_dropping_union() {
        let base = test_geo(&["country", "city", "geo_id"], &["中国", "", "42"]);
        let overlay = test_geo(&["country", "city", "longitude"], &["", "上海", "121.5"]);
        let merged = merge_geo(&base, &overlay, ChainMode::MergeOverride);

        assert_eq!(
            merged.field_names(),
            ["country", "city", "geo_id", "longitude"]
        );
        assert_eq!(merged.to_pipe(), "中国|上海|42|121.5");
        assert_eq!(merged.get("country"), "中国");
        assert_eq!(merged.city(), "上海");
        assert_eq!(merged.geo_id(), Some(42));
        assert!(merged.to_json().contains("\"longitude\":121.5"));
    }

    #[test]
    fn t_rel_eq_fmt_native_float_buf_matches_reference() {
        let cases = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -0.0,
            0.0,
            1.0,
            -39.0,
            116.4,
            -3.5,
            43.864010,
            1e16,
            9.2e18,
            9223372036854774784.0,
            9223372036854775808.0,
            -9223372036854775808.0,
            1e20,
        ];
        for f in cases {
            let mut buf = [0u8; 32];
            let len = fmt_native_float_buf(f, &mut buf).expect("fits in 32-byte InlineBuf");
            let fast = std::str::from_utf8(&buf[..len]).expect("ASCII");
            let reference = fmt_native_float(f);
            assert_eq!(fast, reference, "mismatch for float {f:?}");
        }
    }

    #[test]
    fn t_rel_eq_norm_key_and_normalized_eq() {
        let keys = [
            "country_code",
            "Country-Code",
            "GEO_ID",
            "as-domain",
            "usage_type",
            "城市_name-1",
            &format!("A{}", "B_-".repeat(25)),
        ];
        for a in keys {
            assert_eq!(norm_key_buf(a).as_ref(), normalize_key(a));
            for b in keys {
                assert_eq!(
                    normalized_eq(a, b),
                    normalize_key(a) == normalize_key(b),
                    "normalized_eq mismatch for ({a:?}, {b:?})"
                );
            }
        }
    }

    #[test]
    fn t_rel_eq_fmt_uint_buf_matches_to_string() {
        for v in [0u32, 1, 9, 10, 99, 123456, u32::MAX / 2, u32::MAX] {
            let mut buf = [0u8; 32];
            let len = fmt_uint_buf(v, &mut buf);
            let fast = std::str::from_utf8(&buf[..len]).expect("ASCII");
            assert_eq!(fast, v.to_string(), "mismatch for uint {v}");
        }
    }

    #[test]
    fn t_entry_off_and_read_arr_overflow_fail_closed() {
        let off = entry_off_of(u64::MAX, u64::MAX, u32::MAX, 4096);
        assert_eq!(off, usize::MAX);
        let data = [1u8, 2, 3, 4, 5, 6, 7, 8];
        assert!(read_arr::<4>(&data, off).is_none());
        assert!(read_arr::<4>(&data, usize::MAX - 2).is_none());
    }

    #[test]
    fn t_parse_metadata_short_and_overflow_offsets_fail_closed() {
        let empty = parse_metadata(&[], 0);
        assert!(empty.version_name.is_empty() && empty.field_names.is_empty());

        let short = parse_metadata(&[0u8; 8], 1);
        assert!(short.version_name.is_empty() && short.field_names.is_empty());

        let mut header = [0u8; 192];
        header[8] = 4;
        let overflow = parse_metadata(&header, u64::MAX - 1);
        assert!(overflow.version_name.is_empty() && overflow.field_names.is_empty());
    }
}
