import array
import functools
import json
import mmap
import os
import socket
import struct
import sys
import threading
import zlib
from collections import namedtuple
from enum import Enum

if sys.version_info < (3, 10):
    raise SystemExit(
        "ERROR: qzdb requires Python 3.10+ (running %s). "
        "Use python3.12+ or run via ip-qzdb-sdk/run_all_tests.sh, "
        "which auto-selects a supported interpreter." % sys.version.split()[0]
    )

SENTINEL = 0x80000000
SENTINEL_MASK_24 = 0x7FFFFF
SENTINEL_MASK_31 = 0x7FFFFFFF
# 走查热路径专用：模块级预绑定，免去每次调用 struct.Struct('<I') 的构造开销
_unpack_u32_from = struct.Struct('<I').unpack_from
_unpack_u16_from = struct.Struct('<H').unpack_from
_unpack_u64_from = struct.Struct('<Q').unpack_from
_unpack_f32_from = struct.Struct('<f').unpack_from
_unpack_f64_from = struct.Struct('<d').unpack_from
MAX_POOL_COUNT = 1 << 26


def _is_json_number(val):
    """Strict JSON-number lexeme check, aligned verbatim with C#
    ``GeoInfo.IsJsonNumber``: rejects "1." / ".5" / "01" / "+1" etc.
    (a float() round-trip would also accept NaN/Infinity, which are not
    valid JSON, and re-format "116.400000" to "116.4" breaking the
    cross-language byte-parity of to_json())."""
    n = len(val)
    if n == 0:
        return False
    i = 0
    if val[0] == '-':
        if n == 1:
            return False
        i = 1
    if i >= n:
        return False
    if val[i] == '0':
        i += 1
        if i < n and '0' <= val[i] <= '9':
            return False
    else:
        if not ('1' <= val[i] <= '9'):
            return False
        i += 1
        while i < n and '0' <= val[i] <= '9':
            i += 1
    if i < n and val[i] == '.':
        i += 1
        frac_start = i
        while i < n and '0' <= val[i] <= '9':
            i += 1
        if i == frac_start:
            return False
    if i < n and val[i] in 'eE':
        i += 1
        if i < n and val[i] in '+-':
            i += 1
        exp_start = i
        while i < n and '0' <= val[i] <= '9':
            i += 1
        if i == exp_start:
            return False
    return i == n

# ---------------------------------------------------------------------------
# Edition registry (FORMAT §3.1 / §10.3).
#
# The file is self-describing: `Header.VersionMask` (offset 6) and each
# `GROUP_SCHEMA.groupId` carry a one-hot edition bitmask. That bitmask — not
# the field count — is the authoritative edition signal. EDITION_BY_BIT is the
# spec's bit -> name registry; adding a future edition means appending one bit
# here and one row to EDITION_FIELD_NAMES, with no parser changes anywhere.
# ---------------------------------------------------------------------------
EDITION_BY_BIT = ('std', 'asn', 'pro', 'max', 'ult')  # bit0..bit4

# Canonical field order per edition (FORMAT appendix 1). Used ONLY when a file
# carries no Metadata `field_names`; never overrides the file's own names.
EDITION_FIELD_NAMES = {
    'std': ('continent', 'country_code', 'country', 'province', 'city', 'isp'),
    'asn': ('continent', 'country_code', 'country', 'isp', 'asn', 'as_name',
            'as_domain', 'usage_type'),
    'pro': ('continent', 'country_code', 'country', 'province', 'city', 'district',
            'geo_id', 'longitude', 'latitude', 'timezone', 'isp'),
    'max': ('continent', 'country_code', 'country', 'province', 'city', 'district',
            'geo_id', 'longitude', 'latitude', 'timezone', 'isp', 'asn', 'as_name',
            'as_domain', 'usage_type'),
    'ult': ('continent', 'continent_en', 'country_code', 'country_alpha3', 'country',
            'country_en', 'province', 'province_en', 'city', 'city_en', 'district',
            'district_en', 'geo_id', 'longitude', 'latitude', 'timezone', 'languages',
            'currency_code', 'phone_prefix', 'emoji_flag', 'isp', 'asn', 'as_name',
            'as_domain', 'usage_type'),
}

# Provenance markers. Identical string values in all 8 SDKs so cross-language
# verification can compare them directly.
EDITION_SOURCE_VERSION_MASK = 'version_mask'  # from VersionMask/groupId (authoritative)
EDITION_SOURCE_METADATA = 'metadata'          # from Metadata primary_version/version_list
EDITION_SOURCE_INFERRED = 'inferred'          # last resort: unique field-count match
EDITION_SOURCE_UNKNOWN = 'unknown'            # genuinely undeterminable

FIELD_NAMES_SOURCE_METADATA = 'metadata'      # file's own Metadata field_names
FIELD_NAMES_SOURCE_EDITION = 'edition'        # canonical table for a known edition
FIELD_NAMES_SOURCE_SYNTHETIC = 'synthetic'    # field_0..field_N-1 placeholders

# Reverse index: field count -> edition, only when the count is unambiguous.
_EDITION_BY_FIELD_COUNT = {}
for _ed, _names in EDITION_FIELD_NAMES.items():
    _EDITION_BY_FIELD_COUNT[len(_names)] = None if len(_names) in _EDITION_BY_FIELD_COUNT else _ed
del _ed, _names


def edition_from_mask(mask):
    """Resolve a one-hot edition bitmask to its name, or '' if not one-hot."""
    if mask <= 0 or (mask & (mask - 1)) != 0:
        return ''  # zero, or more than one bit set -> not a single edition
    bit = mask.bit_length() - 1
    return EDITION_BY_BIT[bit] if bit < len(EDITION_BY_BIT) else ''


def _norm_key(name):
    """Normalize a field name for case/underscore/hyphen-insensitive lookup.

    Matches the cross-language rule (API contract §6): lowercase and drop all
    ``_`` and ``-`` so ``country_code`` == ``countryCode`` == ``COUNTRY_CODE``
    == ``Country-Code``.
    """
    if not isinstance(name, str):
        return ''
    # replace+lower 全部在 C 层执行，短串实测显著快于逐字符 append 循环；
    # 语义等价：先删 '_'/'-' 再小写 == 逐字符跳过分隔符并小写。
    return name.replace('_', '').replace('-', '').lower()


# ── strict IP parsing (SEC-05 / CODE-03) ───────────────────────────

# IPv6 组字符白名单（配合 str.strip 在 C 层判定）
_HEX_DIGITS = '0123456789abcdefABCDEF'


# IP 字符串解析记忆表（PERF）。真实业务里 IP 高度重复（日志/风控/网关），
# 而解析是纯函数，命中即可省掉整段校验：实测重复语料下 620ns → ~30ns。
# 两代有界缓存（generational FIFO，替代旧「满则整体清空」）：当前代满 8192 条
# 即整体轮换为上代（单次全局重绑定，O(1)，不清空不遍历）；上代命中即晋升回
# 当前代——高基数流量下高频 IP 跨代存活、随机 IP 两代内消亡，峰值内存与旧
# 实现一致（两代合计 16K 条，单条约 150 字节 ≈ 2.5MB）。当前代命中路径仍只有
# 一次 dict.get，热路径零额外开销。
# 非法解析（None）不入缓存：与 Node.js 一致，随机非法串无法污染缓存。
# CPython 下 dict 读写受 GIL 保护；free-threaded（PEP 703）下 dict 本身线程安全，
# 代际轮换是单次全局重绑定（原子），最坏情况偶发未命中重算——不影响正确性。
_PARSE_MEMO_CAP = 16384          # 两代合计上限（峰值内存不变）
_PARSE_MEMO_GEN_CAP = _PARSE_MEMO_CAP // 2
_parse_memo = {}                 # 当前代
_parse_memo_prev = {}            # 上一代：命中即晋升，热点条目跨代存活
_PARSE_MEMO_MISS = object()


def _parse_memo_clear():
    """清空解析记忆表（长跑进程想主动回收这几 MB 时可调用）。"""
    _parse_memo.clear()
    _parse_memo_prev.clear()


def _parse_memo_insert(s, r):
    """入当前代；满则先轮换（上代=旧当前代，新代从空开始），不逐条淘汰。"""
    global _parse_memo, _parse_memo_prev
    if len(_parse_memo) >= _PARSE_MEMO_GEN_CAP:
        _parse_memo_prev = _parse_memo
        _parse_memo = {}
    _parse_memo[s] = r


def _fast_parse_ip(s):
    """Parse IP string with strict validation (SEC-05).
    Returns (v4_int, None) for IPv4 or (None, v6_bytes) for IPv6.
    Returns None for invalid input. Fail-closed on any whitespace (no silent trim):
    embedded whitespace is rejected by the digit/hex validation below, never trimmed.
    Max length 45.
    """
    if not isinstance(s, str):
        return None
    n = len(s)
    if n == 0 or n > 45:
        return None
    r = _parse_memo.get(s, _PARSE_MEMO_MISS)
    if r is not _PARSE_MEMO_MISS:
        return r
    r = _parse_memo_prev.get(s, _PARSE_MEMO_MISS)
    if r is not _PARSE_MEMO_MISS:
        # 仅当当前代尚有空位时才晋升，绝不在上代命中时触发整代轮换，
        # 否则两组各 8192 个高频 IP 交替访问时会在命中 prev 的瞬间将同代其余 8191 个条目全部驱逐。
        if len(_parse_memo) < _PARSE_MEMO_GEN_CAP:
            _parse_memo[s] = r
        return r
    if ':' not in s:
        r = _fast_parse_ipv4(s)
    else:
        r = _fast_parse_ipv6(s)
    if r is not None:            # 非法解析不入缓存（杜绝负缓存污染）
        _parse_memo_insert(s, r)
    return r


_aton = socket.inet_aton


def _fast_parse_ipv4(s):
    """Strict IPv4 parse. Returns (uint32, None) or None.
    Exactly 4 dot-separated segments, no leading zeros, each 0-255,
    no trailing dot, no empty segments, no port suffix. ASCII-only digits.

    用 C 层原语替代纯 Python 逐段循环（实测 623ns → 317ns）：
      1. 长度、段数、字符白名单、段非空、前导零——全部由 C 实现的 str 方法判定；
      2. 数值与 0-255 范围交给 libc 的 socket.inet_aton，Python 只做一次 bytes→int。

    inet_aton 本身是宽松的（还接受 "1.2.3"、八进制 "010.1.1.1"、十六进制 "0x7f.0.0.1"、
    首尾点、空段等），上面 1 的前置校验已把这些形态全部挡在调用之前；
    因此传入 inet_aton 的必是「4 段非空十进制、每段 ≤255」，这一语义在
    glibc / BSD libc / musl 上一致，不依赖具体实现对宽松形式的宽严差异。

    等价性：12 万条随机 + 敌对语料（前导零全位置枚举、越界数值、非 ASCII 数字、
    空白与 0x/八进制、随机 fuzz）与旧实现逐条差分，0 差异。
    """
    n = len(s)
    # 最短合法 "0.0.0.0" = 7，最长 "255.255.255.255" = 15
    if n < 7 or n > 15:
        return None
    if s.count('.') != 3:
        return None
    # 字符白名单：仅 ASCII 数字与点。顺带拒绝 0x/八进制前缀、空白、正负号、
    # 非 ASCII 数字（全角１２３、阿拉伯-印度数字١٢٣、上标² 等）。
    if s.strip('0123456789.'):
        return None
    # 段非空 + 首尾非点（配合 count('.')==3 即「恰好 4 个非空段」）
    if s[0] == '.' or s[-1] == '.' or '..' in s:
        return None
    # 前导零：首段以 '0' 开头且不是单个 "0"；其余段表现为 ".0" 后紧跟数字
    if s[0] == '0' and s[1] != '.':
        return None
    i = s.find('.0')
    while i >= 0:
        c = s[i + 2:i + 3]
        if c and c != '.':
            return None
        i = s.find('.0', i + 1)
    try:
        b = _aton(s)
    except OSError:
        return None
    return (int.from_bytes(b, 'big'), None)


def _fast_parse_ipv6(s):
    """Strict IPv6 parse. Returns (None, bytes(16)) or None.
    Max one '::', ≤8 groups, reject %zone, allow last 32 bits as
    IPv4 dotted decimal.  ::ffff:a.b.c.d → extracted as V4.
    """
    if '%' in s:
        return None
    dc = s.find('::')
    if dc >= 0:
        if s.find('::', dc + 2) >= 0:
            return None
        lft = s[:dc]
        rgt = s[dc + 2:]
    else:
        lft = s
        rgt = ''
    lg = lft.split(':') if lft else []
    rg = rgt.split(':') if rgt else []
    if lg == ['']:
        lg = []
    if rg == ['']:
        rg = []
    for g in lg:
        if not g:
            return None
    for g in rg:
        if not g:
            return None
    allg = lg + rg
    has_v4 = False
    v4_int = 0
    # 记录右段组数（v4 提取后会改动 rg/lg，故先留存原始长度）
    rg_len = len(rg)
    if allg and '.' in allg[-1]:
        vr = _fast_parse_ipv4(allg[-1])
        if vr is None:
            return None
        v4_int = vr[0]
        has_v4 = True
        allg = allg[:-1]
        # Pop from rg/lg too so the hex-iteration loop doesn't see the V4 group
        if rg:
            rg.pop()
        else:
            lg.pop()
    # 内嵌 IPv4 必须位于地址末尾（最后 32 位）。若带 "::" 压缩且 v4 落在 "::" 之前
    # （rgt 为空，即 "a.b.c.d::" 形态），属于非法地址，netip 同样拒绝，这里显式拒绝。
    if has_v4 and dc >= 0 and rg_len == 0:
        return None
    ng = len(allg)
    v4_slots = 2 if has_v4 else 0
    if dc >= 0:
        if ng + v4_slots > 7:
            return None
    else:
        if ng + v4_slots != 8:
            return None
    for g in allg:
        # 仅接受 0-9 a-f A-F；拒绝 + - _ 0x 空白、非 ASCII 等（与 Rust 逐字符白名单对齐）。
        # str.strip 白名单在 C 层完成；旧实现逐字符查 256 项表，遇到 ord>255 的字符
        # （如 "::中"）会抛 IndexError 穿透 find_str / lookup_* / find_batch。
        if len(g) > 4 or g.strip(_HEX_DIGITS):
            return None
    zeros = 8 - ng - v4_slots
    if zeros < 0:
        return None
    # 组已过白名单，int(g, 16) 只会看到 1~4 位 ASCII 十六进制，不会触发其宽松语法
    # （下划线、空白、正负号）。直接累积为 128 位整数，免去逐字符移位循环。
    v = 0
    for g in lg:
        v = (v << 16) | int(g, 16)
    v <<= zeros << 4
    for g in rg:
        v = (v << 16) | int(g, 16)
    if has_v4:
        v = (v << 32) | v4_int
    # ::ffff:x.x.x.x → V4-mapped (高 80 位为 0、随后 16 位为 0xFFFF)
    if (v >> 32) == 0xFFFF:
        return (v & 0xFFFFFFFF, None)
    return (None, v.to_bytes(16, 'big'))


class QzdbError(Exception):
    """Unified error for QZDB operations.

    Attributes:
        code: One of the class-level error code constants.
    """

    NOT_FOUND = 'NOT_FOUND'
    CORRUPTED = 'CORRUPTED'
    OUT_OF_BOUNDS = 'OUT_OF_BOUNDS'
    INVALID_PARAM = 'INVALID_PARAM'
    BAD_HEADER = 'BAD_HEADER'
    BAD_MAGIC = 'BAD_MAGIC'
    UNSUPPORTED = 'UNSUPPORTED'

    def __init__(self, message: str, code: str | None = None):
        super().__init__(message)
        self.code = code


class GeoInfo:
    __slots__ = ('_field_names', '_float_indices', '_name_idx', '_norm_idx', '_pipe', '_values')

    def __init__(self, values=None, field_names=None, float_indices=None, name_idx=None, norm_idx=None):
        self._values = values or []
        self._field_names = field_names or []
        self._float_indices = set()
        self._pipe = None
        if name_idx is not None:
            self._name_idx = name_idx
        elif field_names:
            self._name_idx = {n: i for i, n in enumerate(field_names)}
        else:
            self._name_idx = {}
        # Normalized (case/underscore/hyphen-insensitive) index for get().
        # Snapshot-scoped tables pass a prebuilt map (norm_idx=) so cache-miss
        # resolves skip the per-instance _norm_key() rebuild (API contract §6).
        if norm_idx is not None:
            self._norm_idx = norm_idx
        else:
            self._norm_idx = {}
            for i, n in enumerate(self._field_names):
                self._norm_idx.setdefault(_norm_key(n), i)
        if field_names and float_indices:
            self._float_indices = {field_names[i] for i in float_indices if i < len(field_names)}

    def __getattr__(self, name):
        if name.startswith('_'):
            raise AttributeError(name)
        try:
            name_idx = object.__getattribute__(self, '_name_idx')
            values = object.__getattribute__(self, '_values')
        except AttributeError:
            raise AttributeError(name) from None
        i = name_idx.get(name)
        if i is not None:
            return values[i] if i < len(values) else ''
        raise AttributeError(name)

    def __getstate__(self):
        return {name: object.__getattribute__(self, name) for name in self.__slots__}

    def __setstate__(self, state):
        defaults = {
            '_field_names': [],
            '_float_indices': set(),
            '_name_idx': {},
            '_norm_idx': {},
            '_pipe': None,
            '_values': [],
        }
        for name in self.__slots__:
            object.__setattr__(self, name, state.get(name, defaults[name]))

    def get(self, name):
        """Field access with case/underscore/hyphen-insensitive normalization.

        Returns ``""`` when the field is absent — never raises (API contract §6).
        """
        # Fast path: exact-match against original field names (common case)
        i = self._name_idx.get(name)
        if i is not None:
            return self._values[i] if i < len(self._values) else ''
        # Slow path: normalized lookup
        i = self._norm_idx.get(_norm_key(name))
        if i is not None:
            return self._values[i] if i < len(self._values) else ''
        return ''

    # ── 6 field properties for direct attribute access ────────────
    @property
    def country(self):
        i = self._name_idx.get('country')
        return self._values[i] if i is not None and i < len(self._values) else ''

    @property
    def province(self):
        i = self._name_idx.get('province')
        return self._values[i] if i is not None and i < len(self._values) else ''

    @property
    def city(self):
        i = self._name_idx.get('city')
        return self._values[i] if i is not None and i < len(self._values) else ''

    @property
    def isp(self):
        i = self._name_idx.get('isp')
        return self._values[i] if i is not None and i < len(self._values) else ''

    @property
    def longitude(self):
        i = self._name_idx.get('longitude')
        v = self._values[i] if i is not None and i < len(self._values) else ''
        try: return float(v) if v else None
        except ValueError: return None

    @property
    def latitude(self):
        i = self._name_idx.get('latitude')
        v = self._values[i] if i is not None and i < len(self._values) else ''
        try: return float(v) if v else None
        except ValueError: return None

    # ── semantic getter set (API contract §6) ────────────────────
    # Missing fields return "" (or None for typed getters). get_cidr() is
    # contractually ALWAYS "" because CIDR is not a stored field.

    def get_cidr(self):
        return ''

    # ── typed attribute forms (API contract appendix A.5) ───────────
    # These shadow the raw-string __getattr__ fallback so that direct
    # attribute access returns the same typed values as get_*() methods.

    @property
    def cidr(self):
        # CIDR is not a stored field; contractually always "" (API §6.3).
        return ''

    @property
    def geo_id(self):
        v = self.get('geo_id')
        if not v:
            return None
        try:
            return int(v)
        except ValueError:
            return None

    @property
    def asn(self):
        v = self.get('asn')
        if not v:
            return None
        try:
            return int(v)
        except ValueError:
            return None

    @property
    def usage_type(self):
        return UsageType.from_string(self.get('usage_type'))

    @property
    def country_en(self):
        return self.get('country_en')

    @property
    def province_en(self):
        return self.get('province_en')

    @property
    def city_en(self):
        return self.get('city_en')

    @property
    def district(self):
        return self.get('district')

    def get_geo_id(self):
        return self.geo_id

    @property
    def timezone(self):
        return self.get('timezone')

    @property
    def isp_en(self):
        return self.get('isp_en')

    def get_asn(self):
        return self.asn

    @property
    def as_name(self):
        return self.get('as_name')

    @property
    def as_domain(self):
        return self.get('as_domain')

    def get_usage_type(self):
        return self.usage_type

    @property
    def country_alpha2(self):
        # 数据集以 country_code 存储 ISO 3166-1 alpha-2（如 "CN"），并不存在 country_alpha2 字段；
        # 重定向到 country_code 以返回真实二字码（历史返回 "" 为字段名笔误 bug）。
        return self.get('country_code')

    @property
    def country_alpha3(self):
        return self.get('country_alpha3')

    @property
    def continent(self):
        return self.get('continent')

    @property
    def continent_en(self):
        return self.get('continent_en')

    @property
    def country_code(self):
        return self.get('country_code')

    @property
    def currency_code(self):
        return self.get('currency_code')

    @property
    def currency_name(self):
        return self.get('currency_name')

    @property
    def phone_prefix(self):
        return self.get('phone_prefix')

    @property
    def emoji_flag(self):
        return self.get('emoji_flag')

    @property
    def languages(self):
        return self.get('languages')

    def to_dict(self):
        return {fname: self._values[i] if i < len(self._values) else ''
                for i, fname in enumerate(self._field_names)}

    def to_map(self):
        """Alias of to_dict() — map of field name → value (all string)."""
        return self.to_dict()

    def to_pipe(self):
        # Values already carry their canonical string form (native floats are
        # decoded to 6-decimal strings in the reader), so just join verbatim.
        # 结果 memoize（实例不可变，find_str 高频场景 O(n) join 只做一次，
        # 对齐 C# GeoInfo 的 _pipe 缓存）。
        cached = self._pipe
        if cached is not None:
            return cached
        parts = []
        for i, fname in enumerate(self._field_names):
            val = self._values[i] if i < len(self._values) else ''
            parts.append(str(val))
        out = '|'.join(parts)
        self._pipe = out
        return out

    def to_pipe_string(self):
        """Alias of to_pipe() (API contract §6)."""
        return self.to_pipe()

    def to_json(self):
        """Hand-written JSON serialization (API contract §6).

        Preserves the original snake_case keys. ``longitude`` / ``latitude`` /
        ``asn`` / ``geo_id`` are emitted as JSON numbers — validated by the
        strict JSON-number lexeme (aligned verbatim with C# ``IsJsonNumber``)
        and passed through **as-is** (keeps the 6-decimal pipe form like
        ``116.400000``, no ``float()`` re-serialization); ``null`` when empty
        or not a valid JSON number. All other fields are JSON strings.
        """
        out = []
        for i, fname in enumerate(self._field_names):
            val = self._values[i] if i < len(self._values) else ''
            key = json.dumps(fname, ensure_ascii=False)
            if _norm_key(fname) in ('longitude', 'latitude', 'asn', 'geoid'):
                if val != '' and _is_json_number(val):
                    out.append(f'{key}:{val}')
                else:
                    out.append(f'{key}:null')
            else:
                out.append(f'{key}:{json.dumps(val, ensure_ascii=False)}')
        return '{' + ','.join(out) + '}'

    def __repr__(self):
        return self.to_pipe()

    def __str__(self):
        return self.to_pipe()


# Usage-type metadata indexed by raw value (module-level so it is visible
# during Enum member construction, where class attributes are not yet reachable).
_USAGE_META = {
    "AICrawler": ("AI 爬虫", "AICrawler", "AI 训练 / AI 搜索爬虫（GPTBot、ClaudeBot 等）"),
    "Backbone": ("骨干网", "Backbone", "运营商骨干传输网 / 国际出口"),
    "Broadband": ("宽带", "Broadband", "家庭/企业宽带接入（xDSL、光纤、Cable、拨号等）"),
    "Business": ("企业", "Business", "企业专线 / 企业组网"),
    "CDN": ("CDN", "CDN", "内容分发网络"),
    "Cloud": ("云服务", "Cloud", "公有云 / 托管云（AWS、阿里云、Azure 等）"),
    "DNS": ("DNS", "DNS", "DNS 基础设施 / Anycast DNS"),
    "DataCenter": ("数据中心", "DataCenter", "IDC / 机房托管"),
    "Education": ("教育网", "Education", "高校 / 科研网（CERNET 等）"),
    "Finance": ("金融", "Finance", "银行 / 证券 / 保险等金融机构"),
    "Government": ("政府", "Government", "政务 / 公共机构网络"),
    "IoT": ("物联网", "IoT", "物联网设备接入网络"),
    "Mobile": ("移动网络", "Mobile", "蜂窝移动网络（2G/3G/4G/5G）"),
    "Reserved": ("保留地址", "Reserved", "保留 / 未分配地址"),
    "Satellite": ("卫星互联网", "Satellite", "卫星 / 低轨星座接入（Starlink 等）"),
    "Spider": ("爬虫", "Spider", "通用搜索引擎 / 通用网络爬虫"),
    "Streaming": ("流媒体", "Streaming", "音视频 / 直播流媒体平台"),
    "Unknown": ("", "", "无法判定用途"),
    "": ("", "", ""),
    "VPN": ("VPN/代理", "VPN", "VPN / 代理 / 隐私网络出口"),
}


class UsageType(str, Enum):
    """IP network usage-type (API contract §6 / §7, appendix A.5).

    ``str, Enum`` so known members compare equal to their raw string value
    (``UsageType.CDN == 'CDN'``) and serialize as plain strings. ``from_string`` /
    ``from_raw`` return the enum member for a recognized raw value and the raw
    ``str`` itself for anything else (``UsageType | str`` per appendix A.5).
    """

    AICRAWLER = "AICrawler"
    BACKBONE = "Backbone"
    BROADBAND = "Broadband"
    BUSINESS = "Business"
    CDN = "CDN"
    CLOUD = "Cloud"
    DNS = "DNS"
    DATACENTER = "DataCenter"
    EDUCATION = "Education"
    FINANCE = "Finance"
    GOVERNMENT = "Government"
    IOT = "IoT"
    MOBILE = "Mobile"
    RESERVED = "Reserved"
    SATELLITE = "Satellite"
    SPIDER = "Spider"
    STREAMING = "Streaming"
    UNKNOWN = ""
    VPN = "VPN"

    def __init__(self, value):
        zh, en, desc = _USAGE_META.get(value, ("", value, f"未知用途: {value}"))
        self._zh = zh
        self._en = en
        self._desc = desc
        self._raw = value
        self._known = True

    # accessors (explicit get_* form, API contract §6.x)
    def raw_value(self):
        return self._raw

    def get_display_zh(self):
        return self._zh

    def get_display_en(self):
        return self._en

    def get_description(self):
        return self._desc

    def is_known(self):
        return self._known

    # spec-named attribute forms (appendix A.5)
    @property
    def raw(self):
        return self._raw

    @property
    def display_zh(self):
        return self._zh

    @property
    def display_en(self):
        return self._en

    @property
    def description(self):
        return self._desc

    @classmethod
    def from_string(cls, raw):
        if raw is None or raw == '':
            return cls.UNKNOWN
        known = cls._KNOWN.get(raw.lower())
        if known is not None:
            return known
        return raw  # spec: unknown -> raw str

    @classmethod
    def from_raw(cls, raw):
        return cls.from_string(raw)

    def __repr__(self):
        return f'UsageType({self._raw!r}, known={self._known})'


# Raw -> member lookup (preserves old _KNOWN semantics for callers/tests).
UsageType._KNOWN = {m.value.lower(): m for m in UsageType if m.value}
UsageType._KNOWN["unknown"] = UsageType.UNKNOWN
UsageType._KNOWN[""] = UsageType.UNKNOWN


def _on_snapshot_find_bytes(fn):
    """find_bytes 专用：快照派发必须让位给方法覆盖契约（§10.2 鸭子类型派发）。"""
    @functools.wraps(fn)
    def find_bytes(self, ip_bytes):
        snap = self._snap
        if snap is not None:
            if (type(self) is QzdbReader
                    and 'find_v6_bytes' not in self.__dict__
                    and QzdbReader.find_v6_bytes is _QZDB_READER_FIND_V6_BYTES):
                with snap._pin_lock:
                    if snap._closed:
                        return None
                    snap._active_readers += 1
                try:
                    return fn(snap, ip_bytes)
                finally:
                    snap._pin_exit()
        return fn(self, ip_bytes)
    return find_bytes


def _on_snapshot(fn):
    """把公开查询入口**整条调用链**派发到当前快照对象上执行，并固定活跃读者计数
    以防 3.13t/3.14t/3.15 下并发 close() 触发 BufferError。"""
    @functools.wraps(fn)
    def wrapper(self, *args, **kwargs):
        snap = self._snap
        target = snap if snap is not None else self
        lock = target._pin_lock
        with lock:
            if target._closed:
                return fn(target, *args, **kwargs)
            target._active_readers += 1
        try:
            return fn(target, *args, **kwargs)
        finally:
            with lock:
                target._active_readers -= 1
                should_release = target._pending_close and target._active_readers == 0
            if should_release:
                QzdbReader._release(target)
    return wrapper


class QzdbReader:
    # No singleton. v2.4 removed get_instance() in every language: a process-wide
    # mutable instance made "which file am I querying?" unanswerable under
    # concurrency. Construct readers directly (they are cheap and thread-safe for
    # reads) and use QzdbRegistry when you want process-wide sharing by path.

    @staticmethod
    def _release(obj):
        """关闭 obj 持有的 mmap 并清空引用（幂等；捕获 BufferError 防并发退出竞态）。"""
        if getattr(obj, '_is_mmap', False) and hasattr(obj._data, 'close'):
            try:
                obj._data.close()
            except (OSError, BufferError):
                pass
        obj._data = b''
        obj._is_mmap = False
        obj._v4_jump_arr = None
        obj._v4_nodes_arr = None
        obj._v6_jump_arr = None
        obj._v6_nodes_arr = None

    def _pin_exit(self):
        with self._pin_lock:
            self._active_readers -= 1
            should_release = self._pending_close and self._active_readers == 0
        if should_release:
            self._release(self)

    def close(self):
        """Release mapped file resources. Idempotent — safe to call multiple times.

        若仍有并发查询在途，延迟到最后一个活跃读者退出时关闭 mmap，
        避免 Python 3.13t/3.14t/3.15 下并发 close() 抛出 BufferError。
        """
        self._closed = True
        snap = self.__dict__.get('_snap')
        if snap is not None and snap is not self:
            lock = getattr(snap, '_pin_lock', None)
            if lock is not None:
                with lock:
                    snap._closed = True
                    snap._pending_close = True
                    release_now = snap._active_readers == 0
                if release_now:
                    self._release(snap)
            else:
                snap._closed = True
                self._release(snap)
            # 门面 self._data 与 snap._data 指向同一 mmap 对象；不可在此处直接 close，
            # 否则会撕裂 snap 上仍在途的读者。仅清空门面引用，由 snap 负责最终 munmap。
            self._data = b''
            self._is_mmap = False
            self._v4_jump_arr = None
            self._v4_nodes_arr = None
            self._v6_jump_arr = None
            self._v6_nodes_arr = None
            return
        lock = getattr(self, '_pin_lock', None)
        if lock is not None:
            with lock:
                self._pending_close = True
                release_now = self._active_readers == 0
            if release_now:
                self._release(self)
        else:
            self._release(self)

    def __enter__(self):
        """Context-manager entry (API contract appendix A.5)."""
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        """Context-manager exit — always releases resources."""
        self.close()
        return False

    def __del__(self):
        self.close()

    def __init__(self, db_path=None, group_index=0, verify_crc=True, warmup=False):
        self._data = b''
        self._is_mmap = False
        # 当前快照句柄：公开查询入口经 _on_snapshot 派发到它。未加载时为 None
        # （此时 self 本身就是当前状态，装饰器会回退到 self）；加载/热更新后由
        # _publish 指向新的 shadow。**快照自身的 _snap 恒为 None** —— 若让它自指就
        # 形成引用环，旧快照无法靠引用计数释放，mmap 要等循环 GC 才回收（实测 10 次
        # reload 会滞留 11 个旧快照，每个都攥着一份 mmap；Windows 上还会占住文件）。
        self._snap = None
        self._group_index = group_index
        self._warmup = warmup
        # §10.6: CRC32 verification is ON by default at open time. Pass
        # verify_crc=False only for diagnostics/benchmarks on trusted data.
        self._verify_crc = verify_crc
        self._field_names = []
        self._float_field_indices = set()
        self._version_name = ''
        self._name_idx = {}
        self._norm_idx = {}

        # Header fields
        self._flags = 0
        self._version_mask = 0
        self._has_v4 = False
        self._has_v6 = False
        self._v4_node_24 = False
        self._v6_node_24 = False
        self._v6_jump_bits = 16
        self._pool_count = 0
        self._pool_idx_size = 2
        self._geo_count = 0
        self._row_count = 0
        self._v4_rec_count = 0
        self._v6_rec_count = 0
        self._v4_node_count = 0
        self._v6_node_count = 0
        self._ip_row_size = 6
        self._geo_entry_group_count = 0

        # Metadata (resolved in _resolve_field_names)
        self._build_date = 0
        self._description = ''
        self._primary_version = ''
        self._meta_data_month = ''  # Metadata TLV type=5 (v2.4 authoritative)
        self._scope = ''            # Metadata TLV type=6 (v2.4 authoritative; '' if absent)
        self._edition = ''
        self._edition_source = EDITION_SOURCE_UNKNOWN
        self._field_names_source = FIELD_NAMES_SOURCE_SYNTHETIC
        self._group_ids = []
        self._group_field_names = []
        self._group_name_idx = []
        self._group_norm_idx = []
        self._group_float_indices = []

        # Lifecycle / performance cache
        self._closed = False
        # per-snapshot bounded lock-free GeoInfo cache, direct-mapped with
        # overwrite-on-collision (aligned with Node/PHP). Keyed by slot index
        # in [0, _geo_cache_max); value is (group_index, entry_id, GeoInfo).
        # Hit requires full (group, entry) match — a collision merely recomputes,
        # never returns a wrong value (API contract §3 / §9).
        self._geo_cache = {}
        self._geo_cache_max = 1 << 16
        self._geo_cache_mask = self._geo_cache_max - 1

        # Offsets
        self._off_v4_jump = 0
        self._off_v4_nodes = 0
        self._off_v6_jump = 0
        self._off_v6_nodes = 0
        self._off_ip_row = 0
        self._off_geo_entries = 0
        self._off_pools = 0
        self._off_meta = 0
        self._off_row_schema = 0
        self._off_group_schema = 0

        # Schema and layout cache
        self._group_field_counts = []
        self._group_entry_counts = []
        self._group_dim_masks = []
        self._group_entry_offsets = []

        self._group_strides = []
        self._group_field_widths = []
        self._group_field_offsets = []
        self._group_field_native = []
        self._group_field_native_type = []

        self._group_pools = None
        self._pools_loaded = False
        self._pools_lock = threading.Lock()
        # 串行化 load / reload / reload_buffer：并发热更新只允许一个构建者在跑，
        # 避免两个线程各自基于旧状态构建、互相覆盖（后发先至）。读路径不碰此锁。
        self._reload_lock = threading.RLock()
        self._pin_lock = threading.Lock()
        self._active_readers = 0
        self._pending_close = False
        self._v4_jump_arr = None
        self._v4_nodes_arr = None
        self._v6_jump_arr = None
        self._v6_nodes_arr = None

        if db_path is not None:
            self.load(db_path)  # load() 内部已按 warmup 选项预热，这里不再重复

    @staticmethod
    def _open_source(path, not_found_msg, io_msg, map_msg):
        """打开文件并返回 (data, is_mmap)；load / reload 共用，异常统一翻译为 QzdbError。"""
        try:
            f = open(path, 'rb')
        except FileNotFoundError:
            raise QzdbError(not_found_msg, QzdbError.NOT_FOUND)
        except OSError as exc:
            raise QzdbError(io_msg, QzdbError.CORRUPTED) from exc
        with f:
            try:
                fsize = os.fstat(f.fileno()).st_size
                if fsize >= 1024 * 1024:  # 1MB threshold → mmap for lazy loading
                    return mmap.mmap(f.fileno(), fsize, access=mmap.ACCESS_READ), True
                return f.read(), False
            except OSError as exc:
                raise QzdbError(f'{map_msg}: {exc}', QzdbError.CORRUPTED) from exc

    def load(self, db_path, verify_crc=None, warmup=None):
        with self._reload_lock:
            if verify_crc is not None:
                self._verify_crc = verify_crc
            if warmup is not None:
                self._warmup = warmup
            data, is_mmap = self._open_source(
                db_path,
                f'Database file not found: {db_path}',
                f'Failed to read database file: {db_path}',
                'Failed to memory-map database')
            # 已有快照在服务时（reload 语义）预载词表；首次打开保持懒加载，启动更快。
            shadow = self._build_shadow(data, is_mmap, eager_pools=len(self._data) > 0)
            self._publish(shadow)
            if self._warmup:
                self.Warmup()

    def _build_shadow(self, data, is_mmap, verify_crc=None, eager_pools=False):
        """Build a fully-parsed shadow snapshot from raw bytes (file or buffer).

        A partial load never mutates the live instance, so a parse failure leaves
        the running reader fully intact (Fail-Closed, API contract §2/§4).
        """
        shadow = QzdbReader.__new__(QzdbReader)
        # Seed shadow with this instance's runtime state so methods touching
        # pools/offsets don't hit AttributeError before _parse_header repopulates
        # them (shadow is __new__-born and never runs __init__).
        shadow.__dict__.update(self.__dict__)
        shadow._data = data
        shadow._is_mmap = is_mmap
        # reload 路径显式传 verify_crc=True，而不是临时改写 self._verify_crc：
        # 旧写法在构建抛错时不会还原，会把用户的 verify_crc=False 永久翻成 True，
        # 且两个并发 reload 会互相污染保存值。
        shadow._verify_crc = self._verify_crc if verify_crc is None else verify_crc
        shadow._group_index = self._group_index
        shadow._warmup = self._warmup
        # Reset lazy-pool flags so the new file rebuilds its own pools.
        shadow._pools_loaded = False
        shadow._group_pools = None
        shadow._pools_lock = threading.Lock()
        shadow._pin_lock = threading.Lock()
        shadow._active_readers = 0
        shadow._pending_close = False
        shadow._v4_jump_arr = None
        shadow._v4_nodes_arr = None
        shadow._v6_jump_arr = None
        shadow._v6_nodes_arr = None
        # Fresh per-snapshot GeoInfo cache (old snapshot's cache is dropped).
        shadow._geo_cache = {}
        shadow._closed = False
        # 快照自身的 _snap 必须是 None：上面的 update 把门面的 _snap 也带过来了，要清掉。
        # 装饰器对「_snap is None」的 self 就地执行，语义等价于自指，但不构成引用环。
        shadow._snap = None
        try:
            shadow._parse_header()
            if shadow._verify_crc and not shadow.verify_crc():
                raise QzdbError(
                    'CRC32 checksum mismatch — the .qzdb file is corrupted or truncated',
                    QzdbError.CORRUPTED,
                )
            if eager_pools:
                # 热更新产生的快照在发布前就把词表解码完：发布后读者只读不写，
                # 不存在「在已被替换的旧对象上懒加载」的窗口。
                shadow._ensure_pools_loaded()
        except Exception:
            # Shadow failed — close its mmap if it opened one, then re-raise.
            if shadow._is_mmap and hasattr(shadow._data, 'close'):
                try:
                    shadow._data.close()
                except OSError:
                    pass
            raise
        return shadow

    def _publish(self, shadow):
        """发布一个构建完毕的快照（契约 §2/§3、§五.6）。

        发布后，公开查询入口一律经 ``_on_snapshot`` 派发到 ``self._snap``，于是整条
        调用链都在**同一个**快照对象上执行 —— 换快照不会让一次查询混用两代数据。

        - **不再 disarm shadow**：旧实现把 shadow 的 ``_data`` 清空、``_is_mmap`` 置假，
          是因为那时真正持有 mmap 的是门面。现在 shadow 自己就是查询执行的对象，
          必须继续持有 mmap。
        - **不再显式 close 旧快照的 mmap**：在途查询正以它为 ``self``，显式 close 会让
          它们下一次读取时抛 ``ValueError: mmap closed or invalid``（8 线程查询 + 持续
          reload 可稳定复现）。这里只丢弃引用；最后一个读者返回后引用计数归零，
          mmap 随对象析构自动 munmap —— 与 Go 版「读者持引用即免 munmap」一致。
        - **不再等待 ``_pools_lock``**：读路径已全部走快照，门面不会再被并发地懒加载写入，
          原先「等旧快照上的懒加载写完再换 __dict__」的窗口不复存在。
        - 门面 ``__dict__`` 仍整体替换：元数据 getter 未加装饰器、直接读门面字段，
          必须保持最新；先构建新 dict 再一步替换，也不会出现空 __dict__ 的 AttributeError 窗口。
        """
        new_dict = dict(shadow.__dict__)
        new_dict['_closed'] = False
        # 门面持有当前快照的**强引用**；快照自己不自指，故不形成引用环 —— 旧快照在
        # 最后一个在途查询返回后引用计数即归零，mmap 随析构立刻 munmap。
        new_dict['_snap'] = shadow
        self.__dict__ = new_dict

    def Warmup(self):
        d = self._data
        if d is None or len(d) == 0:
            return
        page_size = 4096
        touch_sum = 0
        if self._has_v4 and self._off_v4_jump > 0:
            start = self._off_v4_jump
            end = min(len(d), start + 65536 * 4)
            for p in range(start, end, page_size):
                touch_sum ^= d[p]
            if self._v4_node_count > 0 and self._off_v4_nodes > 0:
                node_size = 6 if self._v4_node_24 else 8
                n_start = self._off_v4_nodes
                n_end = min(len(d), n_start + self._v4_node_count * node_size)
                for p in range(n_start, n_end, page_size):
                    touch_sum ^= d[p]
        if self._has_v6 and self._off_v6_jump > 0:
            start = self._off_v6_jump
            end = min(len(d), start + (1 << self._v6_jump_bits) * 4)
            for p in range(start, end, page_size):
                touch_sum ^= d[p]
            if self._v6_node_count > 0 and self._off_v6_nodes > 0:
                node_size = 6 if self._v6_node_24 else 8
                n_start = self._off_v6_nodes
                n_end = min(len(d), n_start + self._v6_node_count * node_size)
                for p in range(n_start, n_end, page_size):
                    touch_sum ^= d[p]
        return touch_sum

    def reload(self, path):
        """Hot-swap to a new database file. CRC is ALWAYS forced (API contract §2).

        On failure the old snapshot keeps serving and a QzdbError is raised.
        """
        if not os.path.exists(path) or not os.access(path, os.R_OK):
            raise QzdbError(f'Reload file does not exist: {path}', QzdbError.NOT_FOUND)
        with self._reload_lock:
            data, is_mmap = self._open_source(
                path,
                f'Reload file does not exist: {path}',
                f'Failed to read reload file: {path}',
                'Failed to memory-map reload file')
            shadow = self._build_shadow(data, is_mmap, verify_crc=True, eager_pools=True)
            shadow.Warmup()
            self._publish(shadow)

    def reload_buffer(self, buffer):
        """Hot-swap to a new in-memory buffer (copy semantics). CRC forced."""
        if buffer is None or len(buffer) == 0:
            raise QzdbError('Reload buffer cannot be null or empty', QzdbError.INVALID_PARAM)
        data = bytes(buffer)  # copy protection
        with self._reload_lock:
            shadow = self._build_shadow(data, False, verify_crc=True, eager_pools=True)
            shadow.Warmup()
            self._publish(shadow)

    @staticmethod
    def open_buffer(buffer, group_index=0, verify_crc=True):
        """Build a reader directly from an in-memory buffer (copy semantics).

        The buffer bytes are copied (never aliased) so the caller may free or
        mutate the original afterwards (API contract §4.1 / appendix A.5).
        CRC32 is verified by the underlying reload path before serving.
        """
        if buffer is None or len(buffer) == 0:
            raise QzdbError('open_buffer buffer cannot be null or empty', QzdbError.INVALID_PARAM)
        r = QzdbReader(group_index=group_index, verify_crc=verify_crc)
        r.reload_buffer(buffer)
        return r

    # ---- Fail-Closed primitive readers -------------------------------------
    # §7 / appendix A.8: a malformed or hostile .qzdb must NEVER surface a raw
    # ``struct.error`` / ``IndexError`` / ``OverflowError`` to the caller — every
    # out-of-range access is translated into a structured ``QzdbError``.
    # The ``try`` blocks are zero-cost on the happy path in CPython (the
    # exception table is only consulted when an exception actually fires), so
    # the hot query path keeps its original speed.
    def _oob(self, off, need):
        raise QzdbError(
            f'Read out of bounds: offset={off}, need={need}, size={len(self._data)}',
            QzdbError.CORRUPTED,
        )

    def safe_read_u16(self, off):
        try:
            return _unpack_u16_from(self._data, off)[0]
        except (struct.error, IndexError, OverflowError, TypeError, ValueError):
            self._oob(off, 2)

    def safe_read_u32(self, off):
        try:
            return _unpack_u32_from(self._data, off)[0]
        except (struct.error, IndexError, OverflowError, TypeError, ValueError):
            self._oob(off, 4)

    def safe_read_u64(self, off):
        try:
            return _unpack_u64_from(self._data, off)[0]
        except (struct.error, IndexError, OverflowError, TypeError, ValueError):
            self._oob(off, 8)

    def safe_read_u8(self, off):
        try:
            return self._data[off]
        except (IndexError, OverflowError, TypeError, ValueError):
            self._oob(off, 1)

    def safe_read_u24(self, off):
        d = self._data
        try:
            return d[off] | (d[off + 1] << 8) | (d[off + 2] << 16)
        except (IndexError, OverflowError, TypeError, ValueError):
            self._oob(off, 3)

    def safe_read_u48(self, off):
        d = self._data
        try:
            return (d[off]
                    | (d[off + 1] << 8)
                    | (d[off + 2] << 16)
                    | (d[off + 3] << 24)
                    | (d[off + 4] << 32)
                    | (d[off + 5] << 40))
        except (IndexError, OverflowError, TypeError, ValueError):
            self._oob(off, 6)

    def safe_read_uint_width(self, off, width):
        if width <= 1:
            return self.safe_read_u8(off)
        elif width == 2:
            return self.safe_read_u16(off)
        elif width == 3:
            return self.safe_read_u24(off)
        else:
            return self.safe_read_u32(off)

    # Native scalar field decoder — matches Java readNativeValue() exactly so that
    # cross-language golden vectors are byte-identical:
    #   - float32/float64 -> 6 decimal places (FLOAT6 / "0.000000"); integer-valued
    #     floats drop the decimals (e.g. 116.0 -> "116"); NaN/Inf -> "".
    #   - integer -> decimal string (unsigned for width <= 4).
    def _decode_native(self, nat_type, w, fo):
        d = self._data
        if nat_type == 1:
            try:
                fv = _unpack_f32_from(d, fo)[0] if w == 4 else _unpack_f64_from(d, fo)[0]
            except (struct.error, IndexError, OverflowError, TypeError, ValueError):
                self._oob(fo, 4 if w == 4 else 8)
            # `fv != fv` 是 IEEE 754 NaN 检测的经典写法（NaN 是唯一"不等于自身"的浮点值）。
            # ruff 的 PLR0124（"自己和自己比较"）在这里是误报：这不是笔误，是刻意选择——
            # 单条浮点比较字节码，比 math.isnan(fv) 多一次函数调用/属性查找要快，
            # 而这里是逐条查询都会走到的解码热路径。
            if fv != fv or fv in (float('inf'), float('-inf')):  # noqa: PLR0124
                return ''
            if fv == int(fv):
                return str(int(fv))
            return f'{fv:.6f}'
        return str(self.safe_read_uint_width(fo, w))

    def _parse_header(self):
        d = self._data
        if len(d) < 192:
            raise QzdbError('File too small for QZDB header', QzdbError.CORRUPTED)

        magic = d[:4]
        if magic != b'QZDB':
            raise QzdbError('Invalid magic, expected QZDB', QzdbError.BAD_MAGIC)

        fmt_ver = d[4]
        # §10.1: QZDB's unified HeaderVersion is always 1 (carries GROUP_SCHEMA
        # dynamic-width schema + native scalar support). Older experimental
        # layouts never shipped and are intentionally unsupported — rejecting
        # them here avoids silently mis-parsing a legacy file.
        if fmt_ver != 1:
            raise QzdbError(
                f'Unsupported HeaderVersion: {fmt_ver} (QZDB requires version 1, see FORMAT.md §10.1)',
                QzdbError.UNSUPPORTED,
            )

        self._version_mask = self.safe_read_u16(6)
        self._flags = self.safe_read_u16(8)
        self._has_v4 = bool(self._flags & 1)
        self._has_v6 = bool(self._flags & 2)
        self._v4_node_24 = bool(self._flags & 0x10)
        self._v6_node_24 = bool(self._flags & 0x20)

        self._build_date = self.safe_read_u32(32)

        self._v6_jump_bits = d[11]
        if self._v6_jump_bits == 0:
            self._v6_jump_bits = 16
        # §4.2: V6JumpBits is dynamically estimated in the range 8~20.
        if self._v6_jump_bits < 8 or self._v6_jump_bits > 20:
            raise QzdbError(f'v6_jump_bits out of range [8,20]: {self._v6_jump_bits}', QzdbError.INVALID_PARAM)

        self._pool_count = d[12]
        self._pool_idx_size = d[13]
        if self._pool_idx_size not in (2, 3):
            raise QzdbError(f'pool_idx_size must be 2 or 3, got {self._pool_idx_size}', QzdbError.INVALID_PARAM)
        self._geo_count = self.safe_read_u16(14)
        self._row_count = self.safe_read_u32(20)
        self._v4_rec_count = self.safe_read_u32(24)
        self._v6_rec_count = self.safe_read_u32(28)

        hs = self.safe_read_u32(36)
        if hs != 192:
            raise QzdbError(f'Unexpected header size: {hs}', QzdbError.BAD_HEADER)

        # Offsets
        self._off_row_schema = self.safe_read_u64(40)
        self._off_group_schema = self.safe_read_u64(48)
        self._off_v4_jump = self.safe_read_u64(64)
        self._off_v4_nodes = self.safe_read_u64(72)
        self._off_v6_jump = self.safe_read_u64(80)
        self._off_v6_nodes = self.safe_read_u64(88)
        self._off_ip_row = self.safe_read_u64(96)
        self._off_geo_entries = self.safe_read_u64(104)
        self._off_pools = self.safe_read_u64(136)
        self._off_meta = self.safe_read_u64(144)

        self._v4_node_count = self.safe_read_u32(152)
        self._v6_node_count = self.safe_read_u32(156)
        self._ip_row_size = self.safe_read_u32(160)
        if self._ip_row_size < 1 or self._ip_row_size > 64:
            raise QzdbError(f'ip_row_size out of range [1,64]: {self._ip_row_size}', QzdbError.INVALID_PARAM)
        self._geo_entry_group_count = self.safe_read_u32(164)
        if self._geo_entry_group_count < 1 or self._geo_entry_group_count > 255:
            raise QzdbError(f'geo_entry_group_count out of range [1,255]: {self._geo_entry_group_count}', QzdbError.INVALID_PARAM)

        # Bounds validation: raise on corrupt files instead of OOB reads.
        #
        # Every section offset in the 192-byte header is attacker-controlled, so
        # each one is validated against the real buffer length *here*, at parse
        # time — never deferred to the query hot path. ``required`` is compared
        # as ``required > dlen - offset`` so the addition can never overflow
        # (mirrors the Go ``checkOffset`` / Rust ``check_offset`` helpers).
        dlen = len(d)
        node_size = 6 if self._v4_node_24 else 8
        v6_node_size = 6 if self._v6_node_24 else 8

        def _chk(offset, required, field):
            if offset == 0:
                return
            if offset > dlen or required > dlen - offset:
                raise QzdbError(
                    f'Section {field} out of bounds (offset={offset}, need={required}, size={dlen})',
                    QzdbError.CORRUPTED,
                )

        # Mandatory trie/row sections.
        _chk(self._off_v4_jump, 65536 * 4, 'v4_jump')
        _chk(self._off_v4_nodes, self._v4_node_count * node_size, 'v4_nodes')
        _chk(self._off_v6_jump, (1 << self._v6_jump_bits) * 4, 'v6_jump')
        _chk(self._off_v6_nodes, self._v6_node_count * v6_node_size, 'v6_nodes')
        _chk(self._off_ip_row, self._row_count * self._ip_row_size, 'ip_row')
        # Optional/variable-length sections: only the minimum header of each
        # section is validated here; the walkers below re-check every step.
        _chk(self._off_geo_entries, 1, 'geo_entries')
        _chk(self._off_pools, 4, 'pools')
        _chk(self._off_meta, 4, 'meta')
        _chk(self._off_row_schema, 4, 'row_schema')
        _chk(self._off_group_schema, 2, 'group_schema')

        self._parse_row_schema(d, dlen)
        self._parse_groups(d, dlen, _chk)
        self._resolve_field_names()
        self._repair_dim_masks()
        self._build_trie_arrays()

    def _parse_row_schema(self, d, dlen):
        # ROW_SCHEMA parsing (v5 dynamic-width IPRow schema):
        #   byte[sp+0]     = fieldCount
        #   byte[sp+1]     = stride (== IPRowSize)
        #   byte[sp+2..3]  = reserved (uint16)
        #   per field (4B): FieldId(1) | Width(1) | FieldOffset(1) | flags(1)
        self._row_geo_width = 3
        self._row_asn_width = 3
        self._row_usage_width = 0
        self._row_geo_offset = 0
        self._row_asn_offset = 3
        self._row_usage_offset = 6
        if self._off_row_schema <= 0:
            return
        sp = self._off_row_schema
        f_count = d[sp] & 0xFF
        schema_stride = d[sp + 1] & 0xFF
        wpos = sp + 4
        if f_count < 1 or f_count > 8 or schema_stride != self._ip_row_size or f_count * 4 > dlen - wpos:
            raise QzdbError(
                f'Invalid ROW_SCHEMA (fieldCount={f_count}, stride={schema_stride}, ipRowSize={self._ip_row_size})',
                QzdbError.CORRUPTED,
            )
        geo_w, asn_w, usage_w = 0, 0, 0
        geo_off, asn_off, usage_off = 0, 0, 0
        seen_fids = 0
        used = [False] * 64
        for _ in range(f_count):
            fid = d[wpos]
            w = d[wpos + 1]
            foff = d[wpos + 2]
            if w < 1 or w > 4 or foff + w > schema_stride:
                raise QzdbError(f'Invalid ROW_SCHEMA field width/offset: width={w}, offset={foff}', QzdbError.CORRUPTED)
            for b in range(foff, foff + w):
                if used[b]:
                    raise QzdbError(f'Overlapping ROW_SCHEMA field offset: {foff}', QzdbError.CORRUPTED)
                used[b] = True
            if fid < 8:
                if seen_fids & (1 << fid):
                    raise QzdbError(f'Duplicate ROW_SCHEMA field id: {fid}', QzdbError.CORRUPTED)
                seen_fids |= (1 << fid)
            if fid == 0:
                geo_w, geo_off = w, foff
            elif fid == 1:
                asn_w, asn_off = w, foff
            elif fid == 2:
                usage_w, usage_off = w, foff
            wpos += 4
        if geo_w <= 0:
            raise QzdbError(
                f'ROW_SCHEMA missing geo field (geo_w={geo_w})',
                QzdbError.CORRUPTED,
            )
        self._row_geo_width = geo_w
        self._row_asn_width = asn_w
        self._row_usage_width = usage_w
        self._row_geo_offset = geo_off
        self._row_asn_offset = asn_off
        self._row_usage_offset = usage_off

    def _parse_groups(self, d, dlen, chk):
        # GeoEntryOffsets[4]
        self._group_entry_offsets = [self.safe_read_u48(168 + i * 6) for i in range(4)]

        # Parse GroupMetadataTable (at off_geo_entries).
        gm_off = self._off_geo_entries
        group_count = self.safe_read_u8(gm_off)
        gm_off += 1

        actual_groups = min(group_count, max(1, self._geo_entry_group_count), 4)
        if actual_groups < 1:
            raise QzdbError('GroupMetadataTable groupCount is 0', QzdbError.CORRUPTED)
        if actual_groups * 7 > dlen - gm_off:
            raise QzdbError('GroupMetadataTable truncated', QzdbError.CORRUPTED)
        self._group_field_counts = [0] * actual_groups
        self._group_entry_counts = [0] * actual_groups
        self._group_dim_masks = [0] * actual_groups
        self._group_ids = [0] * actual_groups

        for gi in range(actual_groups):
            self._group_field_counts[gi] = self.safe_read_u8(gm_off)
            gm_off += 1
            self._group_entry_counts[gi] = self.safe_read_u32(gm_off)
            gm_off += 4
            self._group_dim_masks[gi] = self.safe_read_u16(gm_off)
            gm_off += 2

        self._group_strides = [0] * actual_groups
        self._group_field_widths = [None] * actual_groups
        self._group_field_offsets = [None] * actual_groups
        self._group_field_native = [None] * actual_groups
        self._group_field_native_type = [None] * actual_groups

        schema_fld_counts = [None] * actual_groups
        if self._off_group_schema > 0:
            sp = self._off_group_schema
            gs_group_count = self.safe_read_u16(sp)
            sp += 2
            if gs_group_count < actual_groups:
                raise QzdbError(
                    f'GROUP_SCHEMA covers {gs_group_count} groups, metadata declares {actual_groups}',
                    QzdbError.CORRUPTED,
                )
            for gi in range(min(gs_group_count, actual_groups)):
                if 16 > dlen - sp:
                    raise QzdbError('GROUP_SCHEMA is truncated', QzdbError.CORRUPTED)
                self._group_ids[gi] = self.safe_read_u16(sp)
                sp += 2
                fld_count = self.safe_read_u16(sp)
                sp += 6  # fldCount(2) + skip entryCount(4)
                stride = self.safe_read_u32(sp)
                sp += 8  # stride(4) + skip flags(4)
                if fld_count < 1 or fld_count * 12 > dlen - sp:
                    raise QzdbError(
                        f'Invalid GROUP_SCHEMA field count for group {gi}: {fld_count}',
                        QzdbError.CORRUPTED,
                    )
                schema_fld_counts[gi] = fld_count
                if stride < 1 or stride > 4096:
                    raise QzdbError(f'Invalid GROUP_SCHEMA stride for group {gi}: {stride}', QzdbError.CORRUPTED)
                self._group_strides[gi] = stride
                widths = [0] * fld_count
                offsets = [0] * fld_count
                natives = [False] * fld_count
                nat_types = [0] * fld_count
                for fi in range(fld_count):
                    sp += 2  # skip slot ordinal fieldId
                    w = d[sp]
                    field_flags = d[sp + 1]
                    sp += 2
                    is_native = (field_flags & 0x01) != 0
                    nat_type = (field_flags >> 1) & 0x03
                    off = self.safe_read_u32(sp)
                    sp += 8  # off(4) + skip poolSectionId(4)
                    valid_w = ((w in (4, 8)) if nat_type == 1 else (1 <= w <= 4)) if is_native else (1 <= w <= 4)
                    if not valid_w or off < 0 or off > stride - w:
                        raise QzdbError(
                            f'Invalid GROUP_SCHEMA field {gi}/{fi}: width={w}, offset={off}, stride={stride}',
                            QzdbError.CORRUPTED,
                        )
                    widths[fi] = w
                    natives[fi] = is_native
                    nat_types[fi] = nat_type
                    offsets[fi] = off
                self._group_field_widths[gi] = widths
                self._group_field_offsets[gi] = offsets
                self._group_field_native[gi] = natives
                self._group_field_native_type[gi] = nat_types

        # INVARIANT: len(widths/offsets/native/native_type[g]) == group_field_counts[g].
        for g in range(actual_groups):
            if self._off_group_schema > 0 and schema_fld_counts[g] is None:
                raise QzdbError(
                    f'GROUP_SCHEMA is missing group {g}',
                    QzdbError.CORRUPTED,
                )
            if schema_fld_counts[g] is not None and schema_fld_counts[g] != self._group_field_counts[g]:
                raise QzdbError(
                    f'GROUP_SCHEMA group {g} fieldCount {schema_fld_counts[g]} != metadata fieldCount {self._group_field_counts[g]}',
                    QzdbError.CORRUPTED,
                )
            fc = self._group_field_counts[g]
            if self._group_strides[g] == 0:
                self._group_strides[g] = fc * self._pool_idx_size
            if self._group_field_widths[g] is None:
                self._group_field_widths[g] = [self._pool_idx_size] * fc
            if self._group_field_offsets[g] is None:
                self._group_field_offsets[g] = [i * self._pool_idx_size for i in range(fc)]
            if self._group_field_native[g] is None:
                self._group_field_native[g] = [False] * fc
            if self._group_field_native_type[g] is None:
                self._group_field_native_type[g] = [0] * fc
            if self._group_entry_counts[g] > 0:
                g_start = self._off_geo_entries + self._group_entry_offsets[g]
                chk(g_start, self._group_entry_counts[g] * self._group_strides[g], f'group_{g}_entries')

    def _build_trie_arrays(self):
        """把跳表与 Trie 节点装入 C 连续 array('I')，热路径免 struct.unpack_from。"""
        d = self._data
        mv = memoryview(d)
        need_swap = sys.byteorder != 'little'
        max_nodes = 16_000_000

        def _load_u32_arr(off, count):
            arr = array.array('I')
            arr.frombytes(mv[off:off + count * 4])
            if need_swap:
                arr.byteswap()
            return arr

        def _load_nodes_arr(off, count, node_24):
            if count <= 0 or off <= 0:
                return None
            if count > max_nodes:
                import warnings
                warnings.warn(
                    f'qzdb: node count {count} exceeds max_nodes={max_nodes}; falling back to slower raw reader',
                    RuntimeWarning,
                    stacklevel=2,
                )
                return None
            if not node_24:
                return _load_u32_arr(off, count * 2)
            # 24-bit packed nodes (6 bytes = 2x 24-bit LE) -> uint32 array('I') via
            # C-level slice shuffle (~10x faster than Python loop). Sentinel remains
            # at bit 23 (0x800000); walkers select sentinel/mask from _v*_node_24.
            raw = mv[off:off + count * 6]
            out = bytearray(count * 8)
            out[0::4] = raw[0::3]
            out[1::4] = raw[1::3]
            out[2::4] = raw[2::3]
            arr = array.array('I')
            arr.frombytes(out)
            if need_swap:
                arr.byteswap()
            return arr

        if self._has_v4 and self._off_v4_jump > 0:
            self._v4_jump_arr = _load_u32_arr(self._off_v4_jump, 65536)
            self._v4_nodes_arr = _load_nodes_arr(self._off_v4_nodes, self._v4_node_count, self._v4_node_24)
        if self._has_v6 and self._off_v6_jump > 0:
            self._v6_jump_arr = _load_u32_arr(self._off_v6_jump, 1 << self._v6_jump_bits)
            self._v6_nodes_arr = _load_nodes_arr(self._off_v6_nodes, self._v6_node_count, self._v6_node_24)

    def _repair_dim_masks(self):
        """Metadata-driven fallback for dimensionMask (§5.4 / §6.2).

        A valid current-format file always stores a non-zero dimensionMask in
        GroupMetadataTable, so this normally does nothing. If a group's mask is
        0 (malformed/legacy), we derive it from the group's *resolved field
        names* — never from ``fieldId`` (which is only the slot ordinal
        0..N-1 and carries no cross-edition meaning) and never from the group
        index (the real asn file keeps its asn group at index 0 with a stored
        mask of 0x02, so an index-based rule would be wrong).
        """
        asn_key = _norm_key('asn')
        for g in range(len(self._group_dim_masks)):
            if self._group_dim_masks[g] != 0:
                continue
            names = self._group_field_names[g] if g < len(self._group_field_names) else None
            has_asn = any(_norm_key(n) == asn_key for n in (names or ()))
            self._group_dim_masks[g] = 0x02 if has_asn else 0x01

    def _resolve_field_names(self):
        """Resolve edition + field names from the file's own self-description.

        Both answers are derived from what the file declares, in a strict
        precedence order that is identical in all 8 SDKs (FORMAT §10.3):

        edition      1. GROUP_SCHEMA.groupId / Header.VersionMask one-hot bit
                     2. Metadata primary_version, or a single-entry version_list
                     3. unambiguous field-count match (last resort)
                     4. '' (unknown) — we do not invent an answer
        field_names  1. Metadata field_names, when its arity matches the group
                     2. canonical table for a *known* edition of matching arity
                     3. field_0..field_N-1 placeholders

        get_edition_source() / get_field_names_source() report which rule fired,
        so callers can tell a name read off disk from one filled in by the SDK.
        """
        d = self._data
        off_meta = self._off_meta
        gi = self._group_index if self._group_index < len(self._group_field_counts) else 0

        # reload_buffer()/load_buffer() 复用实例重载时先复位（§8.2：无条目即回落/''）
        self._meta_data_month = ''
        self._scope = ''

        # --- Metadata TLV walk -------------------------------------------------
        meta_field_names = None
        if (self._flags & 4) and off_meta > 0 and off_meta + 4 <= len(d):
            pos = off_meta
            while pos + 4 <= len(d):
                t = d[pos]
                length = self.safe_read_u16(pos + 2)
                if t == 0 or length == 0:
                    break
                # A forged TLV can claim a length that runs past EOF; stop the
                # walk instead of decoding a truncated (and possibly invalid)
                # UTF-8 tail. Well-formed but non-UTF-8 payloads are decoded
                # lossily, matching the Go/Rust readers' behaviour.
                if length > len(d) - (pos + 4):
                    break
                val = d[pos + 4:pos + 4 + length].decode('utf-8', errors='replace')
                if t == 1:
                    self._version_name = val
                elif t == 2:
                    parts = val.split('|')
                    meta_field_names = parts if len(parts) > 1 else val.split(',')
                elif t == 3:
                    self._description = val
                elif t == 4:
                    self._primary_version = val
                elif t == 5:
                    self._meta_data_month = val  # v2.4: authoritative data month
                elif t == 6:
                    self._scope = val  # v2.4: authoritative scope (raw, no trim)
                # Unknown types are skipped by design (FORMAT §8.1).
                pos += 4 + length

        # --- Resolve every group, not just the active one -----------------------
        # dimensionMask repair and per-group field-name lookups both need the
        # names of groups other than the current one, so the whole table is
        # resolved up front (same shape as the Node/Go/Rust/C readers).
        group_count = len(self._group_field_counts)
        self._group_field_names = [None] * group_count
        self._group_name_idx = [None] * group_count
        self._group_norm_idx = [None] * group_count
        self._group_float_indices = [None] * group_count
        group_editions = [''] * group_count
        group_edition_sources = [EDITION_SOURCE_UNKNOWN] * group_count
        group_name_sources = [FIELD_NAMES_SOURCE_SYNTHETIC] * group_count

        for g in range(group_count):
            n_fields = self._group_field_counts[g]

            # edition: this group's own bitmask first, then the file-level mask.
            mask = self._group_ids[g] if g < len(self._group_ids) and self._group_ids[g] else self._version_mask
            edition = edition_from_mask(mask)
            source = EDITION_SOURCE_VERSION_MASK
            if not edition:
                edition = self._primary_version.strip()
                if not edition:
                    tokens = [t.strip() for t in self._version_name.split(',') if t.strip()]
                    if len(tokens) == 1:
                        edition = tokens[0]
                if edition:
                    source = EDITION_SOURCE_METADATA
            if not edition:
                edition = _EDITION_BY_FIELD_COUNT.get(n_fields) or ''
                source = EDITION_SOURCE_INFERRED if edition else EDITION_SOURCE_UNKNOWN

            # field names
            if meta_field_names and len(meta_field_names) == n_fields:
                g_names = list(meta_field_names)
                g_names_source = FIELD_NAMES_SOURCE_METADATA
            else:
                canonical = EDITION_FIELD_NAMES.get(edition)
                if canonical and len(canonical) == n_fields:
                    g_names = list(canonical)
                    g_names_source = FIELD_NAMES_SOURCE_EDITION
                else:
                    g_names = [f'field_{i}' for i in range(n_fields)]
                    g_names_source = FIELD_NAMES_SOURCE_SYNTHETIC

            self._group_field_names[g] = g_names
            group_editions[g] = edition
            group_edition_sources[g] = source
            group_name_sources[g] = g_names_source
            # Per-group lookup tables, built once here so _resolve_geo() never
            # pays for rebuilding them and never borrows another group's names.
            g_name_idx = {}
            g_norm_idx = {}
            for i, n in enumerate(g_names):
                g_name_idx.setdefault(n, i)
                g_norm_idx.setdefault(_norm_key(n), i)
            self._group_name_idx[g] = g_name_idx
            self._group_norm_idx[g] = g_norm_idx
            self._group_float_indices[g] = {i for i, n in enumerate(g_names)
                                            if _norm_key(n) in ('longitude', 'latitude')}

        names = self._group_field_names[gi] if gi < group_count else []
        self._edition = group_editions[gi] if gi < group_count else ''
        self._edition_source = group_edition_sources[gi] if gi < group_count else EDITION_SOURCE_UNKNOWN
        self._field_names = names
        self._field_names_source = (group_name_sources[gi] if gi < group_count
                                    else FIELD_NAMES_SOURCE_SYNTHETIC)
        self._name_idx = {n: i for i, n in enumerate(names)}
        self._norm_idx = {}
        for i, n in enumerate(names):
            self._norm_idx.setdefault(_norm_key(n), i)
        self._float_field_indices = {i for i, n in enumerate(names)
                                     if _norm_key(n) in ('longitude', 'latitude')}

    def _ensure_pools_loaded(self):
        if self._pools_loaded:
            return
        with self._pools_lock:
            if self._pools_loaded:
                return

            group_count = len(self._group_field_counts)
            # 局部构建、末尾一次性赋值：不再把半成品 [None]*n 暴露到 self 上。
            # 否则并发 reload 替换 __dict__ 后，下面的逐项填充会落到新快照里。
            pools = [None] * group_count

            if self._off_pools <= 0:
                self._group_pools = pools
                self._pools_loaded = True
                return

            pool_cursor = self._off_pools
            pool_end = self._off_meta if self._off_meta > 0 else len(self._data)
            d = self._data

            for g in range(group_count):
                field_count = self._group_field_counts[g]
                group_pool_list = []
                natives = self._group_field_native[g]
                for f in range(field_count):
                    if natives and f < len(natives) and natives[f]:
                        group_pool_list.append([])
                        continue

                    if pool_cursor + 4 > pool_end:
                        raise QzdbError(
                            f'String pool {g}/{f} header exceeds POOLS section',
                            QzdbError.CORRUPTED,
                        )
                    count = self.safe_read_u32(pool_cursor)
                    pool_cursor += 4
                    if self._off_row_schema > 0:
                        pool_cursor += 4
                    # Security guard: unbounded count would OOM on count+1 offsets.
                    if count > MAX_POOL_COUNT:
                        raise QzdbError(
                            f'String pool {g}/{f} count {count} exceeds limit',
                            QzdbError.CORRUPTED,
                        )
                    if count == 0:
                        group_pool_list.append([])
                        continue

                    # The (count + 1) offset table must fit inside the POOLS
                    # section; `count` came straight off disk, so this is the
                    # boundary that stops a forged pool header from walking the
                    # cursor past EOF.
                    if pool_cursor > pool_end or (count + 1) * 4 > pool_end - pool_cursor:
                        raise QzdbError(
                            f'String pool {g}/{f} offset table exceeds POOLS section',
                            QzdbError.CORRUPTED,
                        )

                    # Read string offsets (batch unpack for performance)
                    fmt = f'<{count + 1}I'
                    offsets = list(struct.unpack_from(fmt, d, pool_cursor))
                    pool_cursor += (count + 1) * 4

                    # Read string data
                    str_base = pool_cursor
                    avail = pool_end - str_base
                    # The offset table is cumulative: offsets[i+1] >= offsets[i]
                    # and the last entry is the total byte length. Monotonicity
                    # MUST be enforced, not merely assumed -- a forged table can
                    # otherwise make every entry span the whole section, so
                    # `count` slices of section-length each amplify into
                    # gigabytes of decoded text (measured 138977 x 11 MB = 7.2 GB
                    # on a single flipped header byte). With start >= prev_end and
                    # end <= tail the slices are disjoint inside [0, tail], which
                    # caps total decoded bytes at `tail`.
                    tail = offsets[count]
                    if tail > avail:
                        raise QzdbError(
                            f'String pool {g}/{f} tail {tail} exceeds available {avail}',
                            QzdbError.CORRUPTED,
                        )
                    g_names = self._group_field_names[g] if g < len(self._group_field_names) else None
                    is_usage = bool(g_names and f < len(g_names) and _norm_key(g_names[f]) == 'usagetype')
                    strings = [''] * count
                    prev_end = 0
                    for s in range(count):
                        start = offsets[s]
                        end = offsets[s + 1]
                        if start < prev_end or end < start or end > tail:
                            raise QzdbError(
                                f'String pool {g}/{f} invalid offsets[{s}]=[{start}, {end}] '
                                f'(prev={prev_end}, tail={tail})',
                                QzdbError.CORRUPTED,
                            )
                        prev_end = end
                        if end > start:
                            val = d[str_base + start:str_base + end].decode(
                                'utf-8', errors='replace')
                            if is_usage and val == 'Unknown':
                                val = ''
                            strings[s] = val
                    pool_cursor += tail
                    group_pool_list.append(strings)
                pools[g] = group_pool_list

            self._group_pools = pools
            self._pools_loaded = True

    # PERF-03: Inlined child reads. Called in hot path, so manual inlining avoids
    # method-call + attribute-lookup overhead per bit.
    def _trie_walk_v4(self, ip_int):
        if not self._has_v4 or self._off_v4_jump <= 0:
            return 0
        jump = self._v4_jump_arr
        nodes = self._v4_nodes_arr
        v4_node_count = self._v4_node_count
        if jump is not None and (nodes is not None or v4_node_count == 0):
            ptr = jump[(ip_int >> 16) & 0xFFFF]
            if ptr == 0:
                return 0
            if ptr & 0x80000000:
                return ptr & 0x7FFFFFFF
            idx = ptr
            suffix = (ip_int & 0xFFFF) << 16
            if self._v4_node_24:
                sentinel, mask = 0x800000, 0x7FFFFF
            else:
                sentinel, mask = 0x80000000, 0x7FFFFFFF
            try:
                for _ in range(16):
                    child = nodes[(idx << 1) | ((suffix >> 31) & 1)]
                    if child & sentinel:
                        return child & mask
                    if child == 0:
                        return 0
                    idx = child
                    suffix <<= 1
            except IndexError:
                return 0
            return 0

        d = self._data
        off_jump = self._off_v4_jump
        off_nodes = self._off_v4_nodes
        v4_node_24 = self._v4_node_24

        hi16 = (ip_int >> 16) & 0xFFFF
        ptr = _unpack_u32_from(d, off_jump + hi16 * 4)[0]
        if ptr == 0:
            return 0
        if ptr & SENTINEL:
            return ptr & SENTINEL_MASK_31

        idx = ptr
        suffix = (ip_int & 0xFFFF) << 16
        if v4_node_24:
            for _ in range(16):
                bit = (suffix >> 31) & 1
                if idx >= v4_node_count:
                    return 0
                noff = off_nodes + idx * 6
                off = noff if bit == 0 else noff + 3
                try:
                    child = _unpack_u32_from(d, off)[0] & 0xFFFFFF
                except struct.error:
                    child = d[off] | (d[off + 1] << 8) | (d[off + 2] << 16)
                if child & 0x800000:
                    return child & 0x7FFFFF
                if child == 0:
                    return 0
                idx = child
                suffix <<= 1
            return 0
        for _ in range(16):
            bit = (suffix >> 31) & 1
            if idx >= v4_node_count:
                return 0
            child = _unpack_u32_from(d, off_nodes + idx * 8 + bit * 4)[0]
            if child & SENTINEL:
                return child & SENTINEL_MASK_31
            if child == 0:
                return 0
            idx = child
            suffix <<= 1
        return 0

    def _trie_walk_v6(self, ip_int):
        if not self._has_v6 or self._off_v6_jump <= 0 or ip_int < 0 or ip_int >= (1 << 128):
            return 0
        return self._trie_walk_v6_bytes(ip_int.to_bytes(16, 'big'))

    def _read_ip_row(self, row_id):
        if row_id <= 0 or row_id >= self._row_count:
            return 0, 0, 0
        off = self._off_ip_row + row_id * self._ip_row_size
        if self._off_row_schema > 0:
            geo_id = self.safe_read_uint_width(off + self._row_geo_offset, self._row_geo_width)
            asn_id = 0
            if self._row_asn_width > 0:
                asn_id = self.safe_read_uint_width(off + self._row_asn_offset, self._row_asn_width)
            usage_type_id = 0
            if self._row_usage_width > 0:
                usage_type_id = self.safe_read_uint_width(off + self._row_usage_offset, self._row_usage_width)
        else:
            geo_id = self.safe_read_u24(off)
            asn_id = self.safe_read_u24(off + 3)
            usage_type_id = self.safe_read_u24(off + 6) if self._ip_row_size >= 9 else 0

        return geo_id, asn_id, usage_type_id

    def _resolve_row_id(self, row_id, group_index):
        entry_id = self._resolve_entry_id(row_id, group_index)
        if entry_id is None:
            return None
        return self._cached_resolve_geo(entry_id, group_index)

    def _resolve_entry_id(self, row_id, group_index):
        """Decode row_id → the geo-entry id consumed by this group.

        Dim-mask priority chain (asn > usage > geo, aligned with Java/C#/Go
        API contract §五.5): a double-set bit in a forged file resolves as
        asn first, never silently drops to geo. Returns None when the row is
        unreachable or the resolved entry id is 0.
        """
        if row_id <= 0 or row_id >= self._row_count:
            return None
        geo_id, asn_id, usage_type_id = self._read_ip_row(row_id)
        mask = self._group_dim_masks[group_index] if group_index < len(self._group_dim_masks) else 0

        if mask & 0x02:
            entry_id = asn_id
        elif mask & 0x04:
            entry_id = usage_type_id
        else:
            entry_id = geo_id

        if entry_id == 0:
            return None
        return entry_id

    def _cached_resolve_geo(self, entry_id, group_index):
        """Per-snapshot bounded lock-free GeoInfo cache (API contract §3/§9).

        Direct-mapped by slot ``(entry_id ^ (entry_id >> 16)) + (group_index << 13)
        & mask``, storing ``(group_index, entry_id, GeoInfo)``. Collision
        overwrites the single slot — the table never "fills up" into a permanent
        cold path, matching Node/PHP. A hit requires the full (group, entry)
        pair to match, so a collision recomputes rather than returning a wrong
        value. ``None`` results are cached too (negative caching is correct for
        its key).
        """
        slot = (((entry_id ^ (entry_id >> 16)) + (group_index << 13))
                & self._geo_cache_mask)
        cache = self._geo_cache
        hit = cache.get(slot)
        if hit is not None and hit[0] == group_index and hit[1] == entry_id:
            return hit[2]
        val = self._resolve_geo(entry_id, group_index)
        cache[slot] = (group_index, entry_id, val)
        return val

    def _resolve_geo(self, entry_id, group_index):
        if group_index < 0 or group_index >= len(self._group_field_counts):
            return None
        if entry_id < 0 or entry_id >= self._group_entry_counts[group_index]:
            return None

        self._ensure_pools_loaded()

        field_count = self._group_field_counts[group_index]
        if field_count <= 0:
            return None

        group_entry_start = self._off_geo_entries + self._group_entry_offsets[group_index]
        stride = self._group_strides[group_index]
        entry_offset = group_entry_start + entry_id * stride

        widths = self._group_field_widths[group_index]
        base_offsets = self._group_field_offsets[group_index]
        natives = self._group_field_native[group_index]
        nat_types = self._group_field_native_type[group_index]

        values = []
        for i in range(field_count):
            w = widths[i]
            fo = entry_offset + base_offsets[i]
            is_native = natives and i < len(natives) and natives[i]
            
            if is_native:
                t = nat_types[i] if nat_types and i < len(nat_types) else 0
                val = self._decode_native(t, w, fo)
            else:
                idx = self.safe_read_uint_width(fo, w)
                group_pool = self._group_pools[group_index]
                if group_pool and i < len(group_pool) and idx < len(group_pool[i]):
                    val = group_pool[i][idx]
                else:
                    val = ''

            values.append(val)

        # Always use *this group's* names — groups can have different field
        # counts, so borrowing the active group's table would mislabel values.
        g_names = self._group_field_names[group_index] or self._field_names
        g_name_idx = self._group_name_idx[group_index] or self._name_idx
        g_norm_idx = (self._group_norm_idx[group_index]
                      if group_index < len(self._group_norm_idx) else None)
        g_floats = self._group_float_indices[group_index]
        if g_floats is None:
            g_floats = self._float_field_indices
        return GeoInfo(values=values, field_names=g_names,
                       float_indices=g_floats,
                       name_idx=g_name_idx,
                       norm_idx=g_norm_idx)

    # ── bytes-based IPv6 helpers ──────────────────────────────────────

    def _trie_walk_v6_bytes(self, ip_bytes):
        if not self._has_v6 or self._off_v6_jump <= 0:
            return 0
        jump_bits = self._v6_jump_bits
        jump = self._v6_jump_arr
        nodes = self._v6_nodes_arr
        v6_node_count = self._v6_node_count

        if jump_bits <= 64:
            hi = ((ip_bytes[0] << 56) | (ip_bytes[1] << 48) | (ip_bytes[2] << 40) | (ip_bytes[3] << 32)
                  | (ip_bytes[4] << 24) | (ip_bytes[5] << 16) | (ip_bytes[6] << 8) | ip_bytes[7])
            idx_jump = (hi >> (64 - jump_bits)) & ((1 << jump_bits) - 1)
        else:
            idx_jump = (int.from_bytes(ip_bytes, 'big') >> (128 - jump_bits)) & ((1 << jump_bits) - 1)

        if jump is not None and (nodes is not None or v6_node_count == 0):
            ptr = jump[idx_jump]
            if ptr == 0:
                return 0
            if ptr & 0x80000000:
                return ptr & 0x7FFFFFFF
            idx = ptr
            if self._v6_node_24:
                sentinel, mask = 0x800000, 0x7FFFFF
            else:
                sentinel, mask = 0x80000000, 0x7FFFFFFF
            try:
                for depth in range(jump_bits, 128):
                    child = nodes[(idx << 1) | ((ip_bytes[depth >> 3] >> (7 - (depth & 7))) & 1)]
                    if child & sentinel:
                        return child & mask
                    if child == 0:
                        return 0
                    idx = child
            except IndexError:
                return 0
            return 0

        d = self._data
        off_jump = self._off_v6_jump
        off_nodes = self._off_v6_nodes
        v6_node_24 = self._v6_node_24
        ptr = _unpack_u32_from(d, off_jump + idx_jump * 4)[0]
        if ptr == 0:
            return 0
        if ptr & SENTINEL:
            return ptr & SENTINEL_MASK_31
        idx = ptr
        if v6_node_24:
            for depth in range(jump_bits, 128):
                bit = (ip_bytes[depth >> 3] >> (7 - (depth & 7))) & 1
                if idx >= v6_node_count:
                    return 0
                noff = off_nodes + idx * 6
                off = noff if bit == 0 else noff + 3
                try:
                    child = _unpack_u32_from(d, off)[0] & 0xFFFFFF
                except struct.error:
                    child = d[off] | (d[off + 1] << 8) | (d[off + 2] << 16)
                if child & 0x800000:
                    return child & 0x7FFFFF
                if child == 0:
                    return 0
                idx = child
        else:
            unpack_u32 = _unpack_u32_from
            for depth in range(jump_bits, 128):
                bit = (ip_bytes[depth >> 3] >> (7 - (depth & 7))) & 1
                if idx >= v6_node_count:
                    return 0
                child = unpack_u32(d, off_nodes + idx * 8 + bit * 4)[0]
                if child & SENTINEL:
                    return child & SENTINEL_MASK_31
                if child == 0:
                    return 0
                idx = child
        return 0

    # ── find / lookup ────────────────────────────────────────────────

    def _find_unlocked(self, ip_str):
        if self._closed:
            return None
        if not ip_str:
            raise QzdbError(f'invalid IP address: {ip_str!r}', QzdbError.INVALID_PARAM)
        parsed = _fast_parse_ip(ip_str)
        if parsed is None:
            raise QzdbError(f'invalid IP address: {ip_str!r}', QzdbError.INVALID_PARAM)
        v4, v6 = parsed
        if v4 is not None:
            return self._find_uint(v4)
        if not self._has_v6:
            return None
        return self._find_v6_bytes(v6)

    @_on_snapshot
    def find(self, ip_str):
        return self._find_unlocked(ip_str)

    def _find_uint(self, ip_int):
        if not self._has_v4:
            return None
        row_id = self._trie_walk_v4(ip_int)
        if row_id == 0:
            return None
        return self._resolve_row_id(row_id & SENTINEL_MASK_31, self._group_index)

    @_on_snapshot
    def find_uint(self, ip_int):
        if self._closed:
            return None
        return self._find_uint(ip_int)

    @staticmethod
    def _extract_v4_mapped(ip_bytes):
        if ip_bytes[10] == 0xFF and ip_bytes[11] == 0xFF and ip_bytes[:10] == b'\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00':
            return ((ip_bytes[12] & 0xFF) << 24 | (ip_bytes[13] & 0xFF) << 16
                    | (ip_bytes[14] & 0xFF) << 8 | (ip_bytes[15] & 0xFF))
        return None

    @_on_snapshot
    def find_v6_bytes(self, ip_bytes):
        """IPv6 lookup using 16-byte packed representation (zero BigInteger alloc).

        An IPv4-mapped IPv6 (``::ffff:a.b.c.d``) is downgraded to the V4 trie,
        matching ``find`` / ``find_bytes`` normalization (API contract §5.3).
        """
        if self._closed:
            return None
        if not self._has_v6:
            return None
        if len(ip_bytes) == 16:
            v4 = self._extract_v4_mapped(ip_bytes)
            if v4 is not None:
                return self._find_uint(v4)
        return self._find_v6_bytes(ip_bytes)

    def _find_v6_bytes(self, ip_bytes):
        row_id = self._trie_walk_v6_bytes(ip_bytes)
        if row_id == 0:
            return None
        # FIX: strip sentinel bit (same as find_uint for V4)
        return self._resolve_row_id(row_id & SENTINEL_MASK_31, self._group_index)

    @_on_snapshot
    def find_v6_uint(self, ip_int):
        if self._closed:
            return None
        if not self._has_v6:
            return None
        row_id = self._trie_walk_v6(ip_int)
        if row_id == 0:
            return None
        # FIX: strip sentinel bit (same as find_uint for V4)
        return self._resolve_row_id(row_id & SENTINEL_MASK_31, self._group_index)

    @_on_snapshot_find_bytes
    def find_bytes(self, ip_bytes):
        """Lookup by raw address bytes: 4 bytes → IPv4, 16 bytes → IPv6.

        An IPv4-mapped IPv6 (``::ffff:a.b.c.d``) is downgraded to the V4 trie.
        Returns ``None`` on no match, closed reader, or invalid length.
        """
        if self._closed:
            return None
        if ip_bytes is None:
            return None
        if len(ip_bytes) == 4:
            v4 = ((ip_bytes[0] & 0xFF) << 24 | (ip_bytes[1] & 0xFF) << 16
                  | (ip_bytes[2] & 0xFF) << 8 | (ip_bytes[3] & 0xFF))
            return self.find_uint(v4)
        if len(ip_bytes) == 16:
            v4 = self._extract_v4_mapped(ip_bytes)
            if v4 is not None:
                return self.find_uint(v4)
            if (type(self) is QzdbReader
                    and 'find_v6_bytes' not in self.__dict__
                    and QzdbReader.find_v6_bytes is _QZDB_READER_FIND_V6_BYTES):
                return self._find_v6_bytes(ip_bytes)
            return self.find_v6_bytes(ip_bytes)
        return None

    # ── field projection (only resolve requested fields) ─────────────

    def _resolve_geo_fields(self, entry_id, group_index, field_indices):
        if group_index < 0 or group_index >= len(self._group_field_counts):
            return [], []
        if entry_id < 0 or entry_id >= self._group_entry_counts[group_index]:
            return [], []
        self._ensure_pools_loaded()
        field_count = self._group_field_counts[group_index]
        if field_count <= 0:
            return [], []
        group_entry_start = self._off_geo_entries + self._group_entry_offsets[group_index]
        stride = self._group_strides[group_index]
        entry_offset = group_entry_start + entry_id * stride
        widths = self._group_field_widths[group_index]
        base_offsets = self._group_field_offsets[group_index]
        natives = self._group_field_native[group_index]
        nat_types = self._group_field_native_type[group_index]
        values = []
        resolved_names = []
        for i in field_indices:
            if i < 0 or i >= field_count:
                values.append('')
                resolved_names.append(f'field_{i}')
                continue
            w = widths[i]
            fo = entry_offset + base_offsets[i]
            is_native = natives and i < len(natives) and natives[i]
            if is_native:
                t = nat_types[i] if nat_types and i < len(nat_types) else 0
                val = self._decode_native(t, w, fo)
            else:
                idx = self.safe_read_uint_width(fo, w)
                group_pool = self._group_pools[group_index]
                if group_pool and i < len(group_pool) and idx < len(group_pool[i]):
                    val = group_pool[i][idx]
                else:
                    val = ''
            values.append(val)
            resolved_names.append(self._field_names[i] if i < len(self._field_names) else f'field_{i}')
        return values, resolved_names

    def _find_row_and_info(self, ip_str):
        """解析 → rowId → GeoInfo，返回 ``(row_id, geo_info)``。

        供批量「连续同 rowId 复用」使用：rowId 相同即可跳过 Trie 之后的
        IPRow 读取、选维与解码缓存探查。非法 IP 与 ``find`` 一样抛 ``QzdbError``。
        """
        if self._closed:
            return 0, None
        if not ip_str:
            raise QzdbError(f'invalid IP address: {ip_str!r}', QzdbError.INVALID_PARAM)
        parsed = _fast_parse_ip(ip_str)
        if parsed is None:
            raise QzdbError(f'invalid IP address: {ip_str!r}', QzdbError.INVALID_PARAM)
        v4, v6 = parsed
        if v4 is not None:
            if not self._has_v4:
                return 0, None
            row_id = self._trie_walk_v4(v4)
        else:
            if not self._has_v6:
                return 0, None
            row_id = self._trie_walk_v6_bytes(v6)
        if row_id == 0:
            return 0, None
        row_id &= SENTINEL_MASK_31
        return row_id, self._resolve_row_id(row_id, self._group_index)

    def _find_fields_unlocked(self, ip_str, field_names=None):
        return self._find_fields_row_and_info(ip_str, field_names)[1]

    def _find_fields_row_and_info(self, ip_str, field_names=None):
        """字段投影查询，返回 ``(row_id, geo_info)``（批量同 rowId 复用入口）。"""
        if self._closed:
            return 0, None
        if field_names is None:
            return self._find_row_and_info(ip_str)
        if not ip_str:
            raise QzdbError(f'invalid IP address: {ip_str!r}', QzdbError.INVALID_PARAM)
        parsed = _fast_parse_ip(ip_str)
        if parsed is None:
            raise QzdbError(f'invalid IP address: {ip_str!r}', QzdbError.INVALID_PARAM)
        v4, v6 = parsed
        if v4 is not None:
            if not self._has_v4:
                return 0, None
            row_id = self._trie_walk_v4(v4)
        else:
            if not self._has_v6:
                return 0, None
            row_id = self._trie_walk_v6_bytes(v6)
        if row_id == 0:
            return 0, None
        row_id &= SENTINEL_MASK_31

        gi = self._group_index
        entry_id = self._resolve_entry_id(row_id, gi)
        if entry_id is None or entry_id >= self._group_entry_counts[gi]:
            return row_id, None

        norm_idx = self._norm_idx
        n = len(field_names)
        field_indices = [-1] * n
        for i in range(n):
            name = field_names[i]
            if isinstance(name, str):
                idx = norm_idx.get(_norm_key(name))
                if idx is not None:
                    field_indices[i] = idx
        values, _ = self._resolve_geo_fields(entry_id, gi, field_indices)
        float_indices = {i for i, source_index in enumerate(field_indices)
                         if source_index in self._float_field_indices}
        return row_id, GeoInfo(values=values, field_names=list(field_names),
                               float_indices=float_indices)

    @_on_snapshot
    def find_fields(self, ip_str, field_names=None):
        """Field-projection query (API contract §9.6, aligned to Java golden).

        Resolves **only** the requested fields directly from the geo entry —
        no full-field decode (Go/Java/C#/C projection parity). Requested
        fields keep the requested order (duplicates kept); unknown fields
        yield ``''`` at their position (input/output length parity);
        all-unknown still returns a GeoInfo. Invalid IP raises ``QzdbError``
        (same as ``find``)， so ``find_batch_fields`` can keep the
        invalid/miss tri-state (§4). Returns ``None`` only when the IP itself
        is not found.
        """
        return self._find_fields_unlocked(ip_str, field_names)

    def field_index(self, field_name):
        """字段名 → 文件内下标（归一化匹配）；未知字段返回 ``-1``。"""
        if not isinstance(field_name, str) or not field_name:
            return -1
        idx = self._norm_idx.get(_norm_key(field_name))
        return -1 if idx is None else idx

    @_on_snapshot
    def find_field(self, ip_str, field_name):
        """单字段直出：只返回指定字段，不构造字段投影列表。

        命中解码缓存时直接返回缓存 ``GeoInfo`` 内的字符串引用（零额外分配）；
        未知字段 / 未命中返回 ``None``；非法 IP 与 ``find`` 一致抛 ``QzdbError``。
        原生数值字段返回的是已格式化字符串（与 ``find().get()`` 一致）。
        """
        gi = self._find_unlocked(ip_str)
        if gi is None:
            return None
        idx = self.field_index(field_name)
        if idx < 0 or idx >= len(gi._values):
            return None
        return gi._values[idx]

    # ── lookup row id / ids ──────────────────────────────────────────

    @_on_snapshot
    def lookup_row_id(self, ip_str):
        if self._closed or not ip_str:
            return 0
        parsed = _fast_parse_ip(ip_str)
        if parsed is None:
            return 0
        v4, v6 = parsed
        if v4 is not None:
            if not self._has_v4:
                return 0
            rid = self._trie_walk_v4(v4)
            return (rid & SENTINEL_MASK_31) if rid != 0 else 0
        if not self._has_v6:
            return 0
        rid = self._trie_walk_v6_bytes(v6)
        return (rid & SENTINEL_MASK_31) if rid != 0 else 0

    @_on_snapshot
    def lookup_row_id_uint(self, ip_int):
        if self._closed or not self._has_v4:
            return 0
        # Strip the sentinel bit so the returned value is a clean 0-based row_id
        # (0 = not found). Mirrors find_uint(), which strips before _resolve_row_id.
        # Without this, callers like lookup_ids()/find_fields() see a huge value
        # (row_id | 0x80000000) and treat it as out-of-bounds → (0,0,0).
        rid = self._trie_walk_v4(ip_int)
        return (rid & SENTINEL_MASK_31) if rid != 0 else 0

    @_on_snapshot
    def lookup_row_id_v6(self, ip_int):
        if self._closed or not self._has_v6:
            return 0
        rid = self._trie_walk_v6(ip_int)
        return (rid & SENTINEL_MASK_31) if rid != 0 else 0

    @_on_snapshot
    def lookup_row_id_v6_bytes(self, ip_bytes):
        if self._closed or not self._has_v6:
            return 0
        rid = self._trie_walk_v6_bytes(ip_bytes)
        return (rid & SENTINEL_MASK_31) if rid != 0 else 0

    @_on_snapshot
    def lookup_ids(self, row_id):
        if self._closed:
            return None
        if row_id <= 0 or row_id >= self._row_count:
            return None
        return RowIds(*self._read_ip_row(row_id))

    @_on_snapshot
    def find_str(self, ip_str):
        if self._closed or not ip_str:
            return ''
        parsed = _fast_parse_ip(ip_str)
        if parsed is None:
            return ''
        v4, v6 = parsed
        if v4 is not None:
            info = self._find_uint(v4)
        elif self._has_v6:
            info = self._find_v6_bytes(v6)
        else:
            return ''
        return '' if info is None else info.to_pipe()

    # ── CIDR reverse lookup (API contract §5 / §8.6) ───────────────
    # The DB does not store CIDR; the most-specific network is rebuilt from the
    # trie leaf depth (= prefix length N), with the network address = the IP's
    # top N bits zeroed. A jump-table hit that is itself a leaf yields prefix =
    # the jump bits already consumed from the root (never a wrong network).

    def _cidr_walk_v4(self, ip_int):
        if not self._has_v4 or self._off_v4_jump <= 0:
            return 0, 0
        jump = self._v4_jump_arr
        nodes = self._v4_nodes_arr
        v4_node_count = self._v4_node_count
        if jump is not None and (nodes is not None or v4_node_count == 0):
            ptr = jump[(ip_int >> 16) & 0xFFFF]
            if ptr == 0:
                return 0, 0
            sentinel = 0x800000 if self._v4_node_24 else 0x80000000
            if ptr & 0x80000000:
                idx, n = 0, 16
                for depth in range(16):
                    if idx >= v4_node_count:
                        break
                    child = nodes[(idx << 1) | ((ip_int >> (31 - depth)) & 1)]
                    if child & sentinel:
                        n = depth + 1
                        break
                    if child == 0:
                        break
                    idx = child
                return ptr & 0x7FFFFFFF, n
            idx = ptr
            mask = 0x7FFFFF if self._v4_node_24 else 0x7FFFFFFF
            suffix = (ip_int & 0xFFFF) << 16
            for step in range(1, 17):
                if idx >= v4_node_count:
                    return 0, 0
                child = nodes[(idx << 1) | ((suffix >> 31) & 1)]
                if child & sentinel:
                    return child & mask, 16 + step
                if child == 0:
                    return 0, 0
                idx = child
                suffix <<= 1
            return 0, 0

        # 回退路径（仅当节点数超过 array('I') 上限时触发）
        d = self._data
        off_jump = self._off_v4_jump
        off_nodes = self._off_v4_nodes
        v4_node_24 = self._v4_node_24
        ptr = _unpack_u32_from(d, off_jump + ((ip_int >> 16) & 0xFFFF) * 4)[0]
        if ptr == 0:
            return 0, 0
        if ptr & SENTINEL:
            idx, n = 0, 16
            for depth in range(16):
                if idx >= v4_node_count:
                    break
                bit = (ip_int >> (31 - depth)) & 1
                child = self._read_raw_child(d, off_nodes, idx, bit, v4_node_24)
                if child & SENTINEL:
                    n = depth + 1
                    break
                if child == 0:
                    break
                idx = child
            return ptr & SENTINEL_MASK_31, n
        idx = ptr
        suffix = (ip_int & 0xFFFF) << 16
        for step in range(1, 17):
            if idx >= v4_node_count:
                return 0, 0
            child = self._read_raw_child(d, off_nodes, idx, (suffix >> 31) & 1, v4_node_24)
            if child & SENTINEL:
                return child & SENTINEL_MASK_31, 16 + step
            if child == 0:
                return 0, 0
            idx = child
            suffix <<= 1
        return 0, 0

    def _cidr_walk_v6(self, ip_int):
        if not self._has_v6 or self._off_v6_jump <= 0:
            return 0, 0
        jump = self._v6_jump_arr
        nodes = self._v6_nodes_arr
        v6_node_count = self._v6_node_count
        jump_bits = self._v6_jump_bits
        idx_jump = (ip_int >> (128 - jump_bits)) & ((1 << jump_bits) - 1)
        if jump is not None and (nodes is not None or v6_node_count == 0):
            ptr = jump[idx_jump]
            if ptr == 0:
                return 0, 0
            sentinel = 0x800000 if self._v6_node_24 else 0x80000000
            if ptr & 0x80000000:
                idx, n = 0, jump_bits
                for depth in range(jump_bits):
                    if idx >= v6_node_count:
                        break
                    child = nodes[(idx << 1) | ((ip_int >> (127 - depth)) & 1)]
                    if child & sentinel:
                        n = depth + 1
                        break
                    if child == 0:
                        break
                    idx = child
                return ptr & 0x7FFFFFFF, n
            idx = ptr
            mask = 0x7FFFFF if self._v6_node_24 else 0x7FFFFFFF
            for depth in range(jump_bits, 128):
                if idx >= v6_node_count:
                    return 0, 0
                child = nodes[(idx << 1) | ((ip_int >> (127 - depth)) & 1)]
                if child & sentinel:
                    return child & mask, depth + 1
                if child == 0:
                    return 0, 0
                idx = child
            return 0, 0

        # 回退路径
        d = self._data
        off_nodes = self._off_v6_nodes
        v6_node_24 = self._v6_node_24
        ptr = _unpack_u32_from(d, self._off_v6_jump + idx_jump * 4)[0]
        if ptr == 0:
            return 0, 0
        if ptr & SENTINEL:
            idx, n = 0, jump_bits
            for depth in range(jump_bits):
                if idx >= v6_node_count:
                    break
                child = self._read_raw_child(d, off_nodes, idx, (ip_int >> (127 - depth)) & 1, v6_node_24)
                if child & SENTINEL:
                    n = depth + 1
                    break
                if child == 0:
                    break
                idx = child
            return ptr & SENTINEL_MASK_31, n
        idx = ptr
        for depth in range(jump_bits, 128):
            if idx >= v6_node_count:
                return 0, 0
            child = self._read_raw_child(d, off_nodes, idx, (ip_int >> (127 - depth)) & 1, v6_node_24)
            if child & SENTINEL:
                return child & SENTINEL_MASK_31, depth + 1
            if child == 0:
                return 0, 0
            idx = child
        return 0, 0

    @staticmethod
    def _read_raw_child(d, off_nodes, idx, bit, is_24):
        if is_24:
            off = off_nodes + idx * 6 + (3 if bit else 0)
            try:
                v = _unpack_u32_from(d, off)[0] & 0xFFFFFF
            except struct.error:
                v = d[off] | (d[off + 1] << 8) | (d[off + 2] << 16)
            return ((v & 0x7FFFFF) | SENTINEL) if (v & 0x800000) else v
        return _unpack_u32_from(d, off_nodes + idx * 8 + bit * 4)[0]

    @staticmethod
    def _format_cidr_v4(ip_int, prefix):
        if prefix <= 0:
            net = 0
        elif prefix >= 32:
            net = ip_int & 0xFFFFFFFF
        else:
            net = ip_int & ((0xFFFFFFFF << (32 - prefix)) & 0xFFFFFFFF)
        return f'{(net >> 24) & 0xFF}.{(net >> 16) & 0xFF}.{(net >> 8) & 0xFF}.{net & 0xFF}/{prefix}'

    @staticmethod
    def _format_cidr_v6(ip_int, prefix):
        if prefix <= 0:
            net = 0
        elif prefix >= 128:
            net = ip_int
        else:
            shift = 128 - prefix
            net = (ip_int >> shift) << shift
        g = [((net >> (112 - i * 16)) & 0xFFFF) for i in range(8)]
        # RFC 5952：最长连续全零段（长度 >= 2 才压缩，并列取最左）
        best_s = -1
        best_l = 0
        cur_s = -1
        cur_l = 0
        for i, v in enumerate(g):
            if v == 0:
                if cur_s < 0:
                    cur_s = i
                    cur_l = 1
                else:
                    cur_l += 1
            else:
                if cur_l > best_l:
                    best_s = cur_s
                    best_l = cur_l
                cur_s = -1
                cur_l = 0
        if cur_l > best_l:
            best_s = cur_s
            best_l = cur_l
        if best_l >= 2:
            left = ':'.join(f'{x:x}' for x in g[:best_s])
            right = ':'.join(f'{x:x}' for x in g[best_s + best_l:])
            return f'{left}::{right}/{prefix}'
        return ':'.join(f'{x:x}' for x in g) + f'/{prefix}'

    @_on_snapshot
    def lookup_cidr(self, ip_str):
        if self._closed or not ip_str:
            return None
        parsed = _fast_parse_ip(ip_str)
        if parsed is None:
            return None
        v4, v6 = parsed
        if v4 is not None:
            row_id, prefix = self._cidr_walk_v4(v4)
            if row_id == 0:
                return None
            return self._format_cidr_v4(v4, prefix)
        v6_int = int.from_bytes(v6, 'big')
        row_id, prefix = self._cidr_walk_v6(v6_int)
        if row_id == 0:
            return None
        return self._format_cidr_v6(v6_int, prefix)

    @_on_snapshot
    def lookup_cidr_uint(self, ip_int):
        if self._closed or not self._has_v4:
            return None
        row_id, prefix = self._cidr_walk_v4(ip_int)
        if row_id == 0:
            return None
        return self._format_cidr_v4(ip_int, prefix)

    @_on_snapshot
    def lookup_cidr_bytes(self, ip_bytes):
        if self._closed or ip_bytes is None:
            return None
        if len(ip_bytes) == 4:
            v4 = ((ip_bytes[0] & 0xFF) << 24 | (ip_bytes[1] & 0xFF) << 16
                  | (ip_bytes[2] & 0xFF) << 8 | (ip_bytes[3] & 0xFF))
            return self.lookup_cidr_uint(v4)
        if len(ip_bytes) == 16:
            v4 = self._extract_v4_mapped(ip_bytes)
            if v4 is not None:
                return self.lookup_cidr_uint(v4)
            v6_int = int.from_bytes(ip_bytes, 'big')
            row_id, prefix = self._cidr_walk_v6(v6_int)
            if row_id == 0:
                return None
            return self._format_cidr_v6(v6_int, prefix)
        return None

    # ── batch / stream (API contract §5) ───────────────────────────

    def find_batch(self, ips):
        """Batch lookup. Per-item three-state semantics preserved; single pin per batch.

        ``error`` is populated with a ``QzdbError`` when an input is invalid
        (API contract §8.2), while a clean miss leaves ``error`` as ``None``.
        """
        if type(self) is not QzdbReader or 'find' in self.__dict__ or QzdbReader.find is not _QZDB_READER_FIND:
            results = []
            for ip in ips:
                try:
                    gi = self.find(ip)
                except QzdbError as e:
                    results.append(BatchResult(ip, None, e))
                    continue
                results.append(BatchResult(ip, gi, None))
            return results
        snap = self._snap
        target = snap if snap is not None else self
        lock = target._pin_lock
        with lock:
            if target._closed:
                return [BatchResult(ip, None, None) for ip in ips]
            target._active_readers += 1
        try:
            results = []
            append = results.append
            find_row = target._find_row_and_info
            last_row = -1
            last_gi = None
            for ip in ips:
                try:
                    row_id, gi = find_row(ip)
                except QzdbError as e:
                    last_row, last_gi = -1, None
                    append(BatchResult(ip, None, e))
                    continue
                # 连续同 rowId（同一 /24 的相邻 IP）直接复用上一条 GeoInfo。
                if row_id != 0 and row_id == last_row:
                    gi = last_gi
                else:
                    last_row, last_gi = row_id, gi
                append(BatchResult(ip, gi, None))
            return results
        finally:
            with lock:
                target._active_readers -= 1
                should_release = target._pending_close and target._active_readers == 0
            if should_release:
                QzdbReader._release(target)

    def find_batch_fields(self, ips, fields):
        if type(self) is not QzdbReader or 'find_fields' in self.__dict__ or QzdbReader.find_fields is not _QZDB_READER_FIND_FIELDS:
            results = []
            for ip in ips:
                try:
                    gi = self.find_fields(ip, fields)
                except QzdbError as e:
                    results.append(BatchResult(ip, None, e))
                    continue
                results.append(BatchResult(ip, gi, None))
            return results
        snap = self._snap
        target = snap if snap is not None else self
        lock = target._pin_lock
        with lock:
            if target._closed:
                return [BatchResult(ip, None, None) for ip in ips]
            target._active_readers += 1
        try:
            results = []
            append = results.append
            find_row = target._find_fields_row_and_info
            last_row = -1
            last_gi = None
            for ip in ips:
                try:
                    row_id, gi = find_row(ip, fields)
                except QzdbError as e:
                    last_row, last_gi = -1, None
                    append(BatchResult(ip, None, e))
                    continue
                if row_id != 0 and row_id == last_row:
                    gi = last_gi
                else:
                    last_row, last_gi = row_id, gi
                append(BatchResult(ip, gi, None))
            return results
        finally:
            with lock:
                target._active_readers -= 1
                should_release = target._pending_close and target._active_readers == 0
            if should_release:
                QzdbReader._release(target)

    def find_stream(self, ips):
        """Three-state lazy stream — alias of :meth:`find_iter` (API contract §8.4).

        Yields a :class:`BatchResult` per input IP, preserving the
        found / not-found / invalid-input distinction. Aligned with the
        ``findStream`` entry point in the other 7 language SDKs.
        """
        yield from self.find_iter(ips)

    def find_iter(self, ips):
        """Three-state lazy stream (API contract §8.4).

        Yields a :class:`BatchResult` per input IP, preserving the
        found / not-found / invalid-input distinction via ``geo_info`` / ``error``.
        """
        if type(self) is not QzdbReader or 'find' in self.__dict__ or QzdbReader.find is not _QZDB_READER_FIND:
            for ip in ips:
                try:
                    gi = self.find(ip)
                except QzdbError as e:
                    yield BatchResult(ip, None, e)
                    continue
                yield BatchResult(ip, gi, None)
            return
        snap = self._snap
        target = snap if snap is not None else self
        lock = target._pin_lock
        with lock:
            if target._closed:
                for ip in ips:
                    yield BatchResult(ip, None, None)
                return
            target._active_readers += 1
        try:
            find_u = target._find_unlocked
            for ip in ips:
                try:
                    gi = find_u(ip)
                except QzdbError as e:
                    yield BatchResult(ip, None, e)
                    continue
                yield BatchResult(ip, gi, None)
        finally:
            with lock:
                target._active_readers -= 1
                should_release = target._pending_close and target._active_readers == 0
            if should_release:
                QzdbReader._release(target)

    # ── metadata introspection (API contract §5) ───────────────────

    def get_field_names(self):
        return self._field_names

    def has_field(self, name):
        return _norm_key(name) in self._norm_idx

    def get_group_count(self):
        return len(self._group_field_counts)

    def get_pool_count(self):
        """Number of string pools declared in the header (offset 12)."""
        return self._pool_count

    def get_edition(self):
        return self._edition

    def get_version_mask(self):
        """Raw ``Header.VersionMask`` (offset 6) — the one-hot edition bitmask.

        bit0=std, bit1=asn, bit2=pro, bit3=max, bit4=ult (FORMAT §3.1).
        """
        return self._version_mask

    def get_edition_source(self):
        """How get_edition() was resolved: version_mask|metadata|inferred|unknown."""
        return self._edition_source

    def get_field_names_source(self):
        """How get_field_names() was resolved: metadata|edition|synthetic.

        ``metadata`` means the names were read from the file. ``edition`` means
        the file omitted them and the SDK supplied the canonical set for its
        declared edition. ``synthetic`` means neither was available and the
        names are positional placeholders, so name-based lookup is meaningless.
        """
        return self._field_names_source

    def get_scope(self):
        """Data scope — Metadata TLV type=6 (v2.4 authoritative; '' if absent, FORMAT §8.2)."""
        return self._scope

    def get_description(self):
        return self._description

    def get_build_time(self):
        if self._build_date > 0:
            y = self._build_date // 10000
            m = (self._build_date // 100) % 100
            d = self._build_date % 100
            return f'{y:04d}-{m:02d}-{d:02d}'
        return ''

    def get_data_month(self):
        # FORMAT §8.2: TLV type=5 is authoritative; Header BuildDate is the fallback.
        if self._meta_data_month:
            return self._meta_data_month
        if self._build_date > 0:
            y = self._build_date // 10000
            m = (self._build_date // 100) % 100
            return f'{y:04d}-{m:02d}'
        return ''

    def get_file_hash(self):
        d = self._data
        if len(d) < 20:
            return ''
        stored = _unpack_u32_from(d, 16)[0]
        return f'{stored:08x}'

    def get_version(self):
        return self._version_name

    @property
    def version(self):
        return self._version_name

    @property
    def field_names(self):
        return self._field_names

    @property
    def version_code(self):
        pc_map = {6: 1, 7: 2, 25: 3}
        return pc_map.get(self._pool_count, 3)

    @property
    def pool_count(self):
        return self._pool_count

    def verify_crc(self) -> bool:
        d = self._data
        if len(d) < 20:
            return False
        stored = _unpack_u32_from(d, 16)[0]
        # Segmented CRC: CRC field counted as zero — no full-buffer copy
        # Segmented CRC using zlib.crc32 naive chaining.
        # zlib.crc32 already XORs the result with 0xFFFFFFFF (final XOR),
        # so we chain directly: zlib.crc32(part2, zlib.crc32(part1)) == zlib.crc32(part1+part2)
        # mmap 切片会整段拷贝（122MB 库即 122MB 瞬时分配）；memoryview 零拷贝。
        mv = memoryview(d)
        crc = zlib.crc32(mv[:16])
        crc = zlib.crc32(b'\x00' * 4, crc)
        if len(d) > 20:
            crc = zlib.crc32(mv[20:], crc)
        return stored == (crc & 0xFFFFFFFF)


_QZDB_READER_FIND_V6_BYTES = QzdbReader.find_v6_bytes
_QZDB_READER_FIND = QzdbReader.find
_QZDB_READER_FIND_FIELDS = QzdbReader.find_fields


# Named result of lookup_ids() — a tuple subclass (API contract appendix A.5).
# Still a tuple, so callers that unpack ``geo_id, asn_id, usage_type_id = ...``
# keep working, while named access (``row.geo_id``) is also available.
RowIds = namedtuple('RowIds', ['geo_id', 'asn_id', 'usage_type_id'])


class BatchResult:
    """Result of a single lookup in a batch/stream (API contract §1).

    Attributes:
        ip: the input IP string.
        geo_info: a ``GeoInfo`` on hit, else ``None``.
        error: a ``QzdbError`` if the lookup raised, else ``None``.
    """

    __slots__ = ('error', 'geo_info', 'ip')

    def __init__(self, ip, geo_info=None, error=None):
        self.ip = ip
        self.geo_info = geo_info
        self.error = error

    @property
    def info(self):
        """Spec-named alias of ``geo_info`` (API contract appendix A.5)."""
        return self.geo_info

    def __repr__(self):
        if self.error is not None:
            return f'BatchResult(ip={self.ip!r}, error={self.error!r})'
        if self.geo_info is None:
            return f'BatchResult(ip={self.ip!r}, geo_info=None)'
        return f'BatchResult(ip={self.ip!r}, geo_info={self.geo_info.to_pipe()!r})'


class QzdbRegistry:
    """Multi-database registry (API contract §1 / §5), thread-safe via RLock."""

    def __init__(self):
        self._readers = {}
        self._lock = threading.RLock()

    def register(self, name, reader):
        if not isinstance(reader, QzdbReader):
            raise QzdbError('registry entry must be a QzdbReader', QzdbError.INVALID_PARAM)
        with self._lock:
            self._readers[name] = reader
        return self

    def get(self, name):
        with self._lock:
            return self._readers.get(name)

    def names(self):
        with self._lock:
            return list(self._readers.keys())

    def _snapshot_readers(self):
        with self._lock:
            return list(self._readers.values())

    def find(self, ip_str):
        for r in self._snapshot_readers():
            gi = r.find(ip_str)
            if gi is not None:
                return gi
        return None

    def find_uint(self, ip_int):
        for r in self._snapshot_readers():
            gi = r.find_uint(ip_int)
            if gi is not None:
                return gi
        return None

    def find_bytes(self, ip_bytes):
        for r in self._snapshot_readers():
            gi = r.find_bytes(ip_bytes)
            if gi is not None:
                return gi
        return None

    def find_fields(self, ip_str, fields=None):
        for r in self._snapshot_readers():
            gi = r.find_fields(ip_str, fields)
            if gi is not None:
                return gi
        return None

    def lookup_row_id(self, ip_str):
        for r in self._snapshot_readers():
            rid = r.lookup_row_id(ip_str)
            if rid != 0:
                return rid
        return 0

    def lookup_cidr(self, ip_str):
        for r in self._snapshot_readers():
            c = r.lookup_cidr(ip_str)
            if c is not None:
                return c
        return None

    def close(self):
        for r in self._snapshot_readers():
            r.close()

    # ── spec-named registry management (API contract §9.5) ──────────

    def register_path(self, name, path, **kwargs):
        """Load a DB from a file path and register it under ``name``."""
        reader = QzdbReader(path, **kwargs)
        with self._lock:
            self._readers[name] = reader
        return self

    def register_buffer(self, name, buffer, **kwargs):
        """Load a DB from an in-memory buffer and register it under ``name``."""
        reader = QzdbReader.open_buffer(buffer, **kwargs)
        with self._lock:
            self._readers[name] = reader
        return self

    def unregister(self, name):
        """Remove a registered reader (no-op if absent)."""
        with self._lock:
            self._readers.pop(name, None)
        return self

    def find_batch(self, ips):
        """Per-IP first-hit across registered readers (three-state BatchResult)."""
        readers = self._snapshot_readers()
        results = []
        for ip in ips:
            gi = None
            err = None
            for r in readers:
                try:
                    gi = r.find(ip)
                except QzdbError as e:
                    err = e
                    gi = None
                if gi is not None:
                    break
            results.append(BatchResult(ip, gi, err))
        return results


# API-contract name for the registry class (appendix A.5).
Registry = QzdbRegistry


def _merge_geo_infos(infos, override):
    """Field-level union of GeoInfo objects (ChainedReader MERGE / MERGE_OVERRIDE).

    Field order = first-seen order across ``infos`` (union, deduped).
    ``override=False`` → earliest non-empty wins; ``True`` → latest non-empty wins.
    Returns ``None`` when ``infos`` is empty.
    """
    if not infos:
        return None
    merged = {}
    order = []
    for gi in infos:
        names = gi._field_names
        vals = gi._values
        for i, name in enumerate(names):
            val = vals[i] if i < len(vals) else ''
            if name not in merged:
                order.append(name)
                merged[name] = val
            elif override:
                if val != '':
                    merged[name] = val
            else:
                if merged[name] == '':
                    merged[name] = val
    if not order:
        return None
    values = [merged[n] for n in order]
    float_idx = {i for i, n in enumerate(order)
                 if _norm_key(n) in ('longitude', 'latitude')}
    name_idx = {}
    norm_idx = {}
    for i, n in enumerate(order):
        name_idx.setdefault(n, i)
        norm_idx.setdefault(_norm_key(n), i)
    return GeoInfo(values=values, field_names=order,
                   float_indices=float_idx,
                   name_idx=name_idx, norm_idx=norm_idx)


class ChainedReader:
    """Chained multi-database reader (API contract §1 / §5 / §9.5).

    Modes (aligned with Node/Go/Java/C#/Rust/C):
      * ``FALLBACK`` — first non-``None`` GeoInfo wins (whole-object).
      * ``MERGE`` — field-level union; earliest non-empty value wins.
      * ``MERGE_OVERRIDE`` — field-level union; latest non-empty value wins.
    """

    MODE_FALLBACK = 'FALLBACK'
    MODE_MERGE = 'MERGE'
    MODE_MERGE_OVERRIDE = 'MERGE_OVERRIDE'

    def __init__(self, readers, masks=None, mode=None):
        self._readers = list(readers) if readers else []
        self._mode = mode or self.MODE_FALLBACK

    def add(self, reader, mask=None):
        if not isinstance(reader, QzdbReader):
            raise QzdbError('chained entry must be a QzdbReader', QzdbError.INVALID_PARAM)
        self._readers.append(reader)
        return self

    @property
    def mode(self):
        return self._mode

    def _resolve(self, lookup):
        if self._mode != self.MODE_FALLBACK:
            override = self._mode == self.MODE_MERGE_OVERRIDE
            infos = [gi for gi in (lookup(r) for r in self._readers) if gi is not None]
            return _merge_geo_infos(infos, override)
        for r in self._readers:
            gi = lookup(r)
            if gi is not None:
                return gi
        return None

    def find(self, ip_str):
        return self._resolve(lambda r: r.find(ip_str))

    def find_uint(self, ip_int):
        return self._resolve(lambda r: r.find_uint(ip_int))

    def find_bytes(self, ip_bytes):
        return self._resolve(lambda r: r.find_bytes(ip_bytes))

    def find_fields(self, ip_str, fields=None):
        if self._mode != self.MODE_FALLBACK and fields:
            # Merge full result first, then project (aligned with Node).
            full = self.find(ip_str)
            if full is None:
                return None
            values = [full.get(f) for f in fields]
            float_idx = {i for i, f in enumerate(fields)
                         if _norm_key(f) in ('longitude', 'latitude')}
            name_idx = {}
            norm_idx = {}
            for i, n in enumerate(fields):
                name_idx.setdefault(n, i)
                norm_idx.setdefault(_norm_key(n), i)
            return GeoInfo(values=values, field_names=list(fields),
                           float_indices=float_idx,
                           name_idx=name_idx, norm_idx=norm_idx)
        for r in self._readers:
            gi = r.find_fields(ip_str, fields)
            if gi is not None:
                return gi
        return None

    def lookup_row_id(self, ip_str):
        for r in self._readers:
            rid = r.lookup_row_id(ip_str)
            if rid != 0:
                return rid
        return 0

    def lookup_cidr(self, ip_str):
        for r in self._readers:
            c = r.lookup_cidr(ip_str)
            if c is not None:
                return c
        return None

    def find_batch(self, ips):
        """Per-IP chain query preserving hit, miss, and error states."""
        results = []
        for ip in ips:
            try:
                results.append(BatchResult(ip, self.find(ip), None))
            except QzdbError as exc:
                results.append(BatchResult(ip, None, exc))
        return results

    # ── spec-named chain factories (API contract §9.5) ──────────────

    @staticmethod
    def chain(*readers):
        """Build a FALLBACK ChainedReader (first non-None GeoInfo wins)."""
        return ChainedReader(list(readers), mode=ChainedReader.MODE_FALLBACK)

    @staticmethod
    def chain_merge(*readers):
        """Build a MERGE ChainedReader — field-level union, earliest non-empty wins."""
        return ChainedReader(list(readers), mode=ChainedReader.MODE_MERGE)

    @staticmethod
    def chain_merge_override(*readers):
        """Build a MERGE_OVERRIDE ChainedReader — field-level union, latest non-empty wins."""
        return ChainedReader(list(readers), mode=ChainedReader.MODE_MERGE_OVERRIDE)

    @property
    def readers(self):
        """The underlying ordered reader list (API contract §9.3)."""
        return list(self._readers)

    @property
    def editions(self):
        """Per-reader edition strings, in chain order (API contract §9.3)."""
        return [r.get_edition() for r in self._readers]

    @property
    def scopes(self):
        """Per-reader scope strings, in chain order (API contract §9.3)."""
        return [r.get_scope() for r in self._readers]

    def close(self):
        for r in self._readers:
            r.close()
