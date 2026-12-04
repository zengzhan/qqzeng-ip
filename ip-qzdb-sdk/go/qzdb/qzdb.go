// Package qzdb 是 QZDB 离线 IP 地理定位数据库的高性能 Go SDK。
//
// 设计要点（对齐 API_CONTRACT.md v2.5）：
//   - 不可变快照（Snapshot）+ atomic.Pointer 原子替换：查询路径无锁、对快照只读。
//   - per-snapshot 有界无锁 GeoInfo 缓存：以 row_id 为键、开放寻址；
//     碰撞只重算、绝不返回错值；缓存命中趋近零分配。
//   - SENTINEL 哨兵位在解码 row_id 之前剥离。
//   - 原生浮点字段严格 6 位小数（整数值无小数点，NaN/Inf 为 ""）。
//   - 构造期 Fail-Closed：Magic / Header / CRC / 截断任一异常均拒绝初始化。
package qzdb

import (
	"encoding/binary"
	"fmt"
	"hash/crc32"
	"math"
	"math/bits"
	"net/netip"
	"os"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"unsafe"
)

// SENTINEL 高位哨兵位（32 位节点）。
const SENTINEL uint32 = 0x80000000

// SENTINEL_MASK_24 / SENTINEL_MASK_31 用于剥离 24/32 位节点的哨兵位。
const (
	SENTINEL_MASK_24 uint32 = 0x7FFFFF
	SENTINEL_MASK_31 uint32 = 0x7FFFFFFF
)

// 派生步数上限（取代魔法常量 1000）：正确 Patricia 树深度不可能超过
// IP 地址位数 + 8（root 余量）；超过即视为敌对文件，拒绝（返回 ErrCorrupted）
// 是正确的 fail-closed 行为。IPv4 = max(32+8, 40) = 40，IPv6 = max(128+8, 40) = 136。
// 本文件 V4 游走使用步骤上限；V6 游走由 `for depth < 128` 构造性有界
// （深度即已消费的地址位数，128 是上限），两者在耗尽仍无叶子/空子时
// 均统一 fail-closed 返回 ErrCorrupted，与畸形链路"静默未命中"划清界限。
const v4AddrBits = 32
const maxTrieWalkSteps = v4AddrBits + 8 // = max(32+8, 40) = 40，IPv4 路径使用

var warmupDrain uint64

// -----------------------------------------------------------------------------
// 版本档次与字段名的自描述契约（FORMAT §10.3）
//
// Header.VersionMask（偏移 6）与每个 GROUP_SCHEMA 组头的 groupId 是同一套 one-hot
// 版本位掩码，这才是判定档次的权威信号；字段个数只能作为最后兜底。
// -----------------------------------------------------------------------------

// EditionByBit 把 one-hot 位序号映射到档次名：bit0..bit4。
var EditionByBit = [...]string{"std", "asn", "pro", "max", "ult"}

// EditionFieldNames 各档次的规范字段顺序（FORMAT 附录 1）。
// 仅在文件没有 Metadata field_names 时使用，永远不覆盖文件自带的字段名。
var EditionFieldNames = map[string][]string{
	"std": {"continent", "country_code", "country", "province", "city", "isp"},
	"asn": {"continent", "country_code", "country", "isp", "asn", "as_name", "as_domain", "usage_type"},
	"pro": {"continent", "country_code", "country", "province", "city", "district", "geo_id",
		"longitude", "latitude", "timezone", "isp"},
	"max": {"continent", "country_code", "country", "province", "city", "district", "geo_id",
		"longitude", "latitude", "timezone", "isp", "asn", "as_name", "as_domain", "usage_type"},
	"ult": {"continent", "continent_en", "country_code", "country_alpha3", "country", "country_en",
		"province", "province_en", "city", "city_en", "district", "district_en", "geo_id",
		"longitude", "latitude", "timezone", "languages", "currency_code", "phone_prefix",
		"emoji_flag", "isp", "asn", "as_name", "as_domain", "usage_type"},
}

// 来源标记：8 种语言取值完全一致，跨语言对拍可直接比较。
const (
	EditionSourceVersionMask = "version_mask" // 来自 VersionMask/groupId（权威）
	EditionSourceMetadata    = "metadata"     // 来自 Metadata primary_version/version_list
	EditionSourceInferred    = "inferred"     // 兜底：字段数唯一匹配
	EditionSourceUnknown     = "unknown"      // 确实判定不出，不臆造

	FieldNamesSourceMetadata  = "metadata"  // 文件自带 Metadata field_names
	FieldNamesSourceEdition   = "edition"   // 已知档次的规范表
	FieldNamesSourceSynthetic = "synthetic" // field_0..field_N-1 占位符
)

// editionByFieldCount 反向索引：字段数 -> 档次，仅在该字段数唯一时有值。
var editionByFieldCount = func() map[int]string {
	m := make(map[int]string, len(EditionFieldNames))
	for ed, names := range EditionFieldNames {
		if _, dup := m[len(names)]; dup {
			m[len(names)] = "" // 有歧义 -> 不猜
			continue
		}
		m[len(names)] = ed
	}
	return m
}()

// EditionFromMask 把 one-hot 版本位掩码解析成档次名；非 one-hot 返回 ""。
func EditionFromMask(mask uint16) string {
	if mask == 0 || mask&(mask-1) != 0 {
		return "" // 0 或多于一位 -> 不是单一档次
	}
	bit := bits.TrailingZeros16(mask)
	if bit < len(EditionByBit) {
		return EditionByBit[bit]
	}
	return ""
}

// Snapshot 是不可变的只读数据视图。构造完成后不再修改，可安全被多 goroutine 并发读取。
type Snapshot struct {
	data    []byte
	release func() // mmap 释放回调；字节加载时为 nil

	// 生命周期由 runtime.SetFinalizer 托管（installSnapshot 时注册）：
	// 读者持引用即保持可达 → finalizer 必不运行 → munmap 不会与读取竞态；
	// 快照被 Close/Reload 卸载且无人引用后，GC 兜底释放 mmap。
	// 查询路径因此只剩一次原子指针 Load，无 RWMutex/引用计数开销。

	groupIndex int

	// Header
	flags              uint16
	hasV4              bool
	hasV6              bool
	v4Node24           bool
	v6Node24           bool
	v6JumpBits         int
	poolCount          int
	poolIdxSize        int
	rowCount           uint64
	v4NodeCount        uint32
	v6NodeCount        uint32
	ipRowSize          int
	geoEntryGroupCount int

	// Offsets
	offV4Jump      uint64
	offV4Nodes     uint64
	offV6Jump      uint64
	offV6Nodes     uint64
	offIPRow       uint64
	offGeoEntries  uint64
	offPools       uint64
	offMeta        uint64
	offRowSchema   uint64
	offGroupSchema uint64

	rowGeoWidth    int
	rowAsnWidth    int
	rowUsageWidth  int
	rowGeoOffset   int
	rowAsnOffset   int
	rowUsageOffset int

	// Group layout
	actualGroups         int
	groupFieldCounts     []int
	groupEntryCounts     []uint32
	groupDimMasks        []uint16
	groupEntryOffsets    []uint64
	groupStrides         []int
	groupFieldWidths     [][]int
	groupFieldOffsets    [][]int
	groupFieldNative     [][]bool
	groupFieldNativeType [][]int
	groupFieldNames      [][]string
	groupPools           [][][]string

	// Field metadata
	fieldNames    []string
	normalizedMap map[string]int
	numericFlags  []bool

	// Meta accessors
	version          string
	description      string
	edition          string
	versionMask      uint16
	editionSource    string
	fieldNamesSource string
	groupIds         []uint16
	dataMonth        string
	buildTimeStr     string
	scope            string

	storedCrc uint32
	crcOnce   sync.Once
	crcVal    uint32

	geoCache *geoCache
}

// closedSnap 哨兵：Close 后占据 snap 槽位，使 publishSnapshot 的 CAS 必然失败——
// Close 与 Reload 并发时快照不可复活（旧实现 Swap(nil) 后 Reload 仍可重新发布）。
var closedSnap = new(Snapshot)

// QzdbReader 是面向用户的查询入口。内部仅持有一个原子指针指向当前快照。
type QzdbReader struct {
	snap atomic.Pointer[Snapshot]
}

// ---------- 基础 LE 读取 ----------

// boundsPanic 是解析期越界访问的统一哨兵，由 buildSnapshot 的 recover 收口为 ErrCodeOutOfBounds，
// 使畸形 .qzdb 文件 Fail-Closed（返回错误而非 panic 导致宿主进程崩溃）。
type boundsPanic struct{ msg string }

func (e *boundsPanic) Error() string { return e.msg }

func safeReadU16(b []byte, off uint64) uint16 {
	if off > uint64(len(b)) || uint64(len(b))-off < 2 {
		panic(&boundsPanic{fmt.Sprintf("readU16 OOB: off=%d len=%d", off, len(b))})
	}
	return binary.LittleEndian.Uint16(b[off:])
}
func safeReadU32(b []byte, off uint64) uint32 {
	if off > uint64(len(b)) || uint64(len(b))-off < 4 {
		panic(&boundsPanic{fmt.Sprintf("readU32 OOB: off=%d len=%d", off, len(b))})
	}
	return binary.LittleEndian.Uint32(b[off:])
}
func safeReadU64(b []byte, off uint64) uint64 {
	if off > uint64(len(b)) || uint64(len(b))-off < 8 {
		panic(&boundsPanic{fmt.Sprintf("readU64 OOB: off=%d len=%d", off, len(b))})
	}
	return binary.LittleEndian.Uint64(b[off:])
}

func (s *Snapshot) readU24(off uint64) uint32 {
	if off > uint64(len(s.data)) || uint64(len(s.data))-off < 3 {
		panic(&boundsPanic{fmt.Sprintf("readU24 OOB: off=%d len=%d", off, len(s.data))})
	}
	d := s.data
	return uint32(d[off]) | uint32(d[off+1])<<8 | uint32(d[off+2])<<16
}
func (s *Snapshot) readU48(off uint64) uint64 {
	if off > uint64(len(s.data)) || uint64(len(s.data))-off < 6 {
		panic(&boundsPanic{fmt.Sprintf("readU48 OOB: off=%d len=%d", off, len(s.data))})
	}
	d := s.data
	return uint64(d[off]) | uint64(d[off+1])<<8 | uint64(d[off+2])<<16 |
		uint64(d[off+3])<<24 | uint64(d[off+4])<<32 | uint64(d[off+5])<<40
}
func (s *Snapshot) readUintWidth(off uint64, width int) uint32 {
	switch {
	case width <= 1:
		if off >= uint64(len(s.data)) {
			panic(&boundsPanic{fmt.Sprintf("readUintWidth OOB: off=%d len=%d", off, len(s.data))})
		}
		return uint32(s.data[off])
	case width == 2:
		return uint32(safeReadU16(s.data, off))
	case width == 3:
		return s.readU24(off)
	default:
		return safeReadU32(s.data, off)
	}
}

// ---------- 快照加载（Fail-Closed） ----------

// deriveGroupFieldNames 按组派生字段名:Metadata TLV 优先(长度须与该组字段数
// 一致),再回落到该组 edition 的 canonical 表,最后 synthetic field_N。
// 与 Python/C#/Java/Rust/Node/PHP 的按组派生同构。
func (s *Snapshot) deriveGroupFieldNames(gi int, metaFields []string, edition string) ([]string, string) {
	numFields := s.groupFieldCounts[gi]
	canonical := EditionFieldNames[edition]
	switch {
	case metaFields != nil && len(metaFields) == numFields:
		return append([]string(nil), metaFields...), FieldNamesSourceMetadata
	case canonical != nil && len(canonical) == numFields:
		return append([]string(nil), canonical...), FieldNamesSourceEdition
	default:
		names := make([]string, numFields)
		for i := range names {
			names[i] = fmt.Sprintf("field_%d", i)
		}
		return names, FieldNamesSourceSynthetic
	}
}

func buildSnapshot(data []byte, release func(), groupIndex int, verifyCrc bool) (snap *Snapshot, err error) {
	// 收口解析期越界访问（畸形文件 DoS）：仅捕获 boundsPanic 哨兵，其余 panic 照常上浮。
	defer func() {
		if r := recover(); r != nil {
			if bp, ok := r.(*boundsPanic); ok {
				snap = nil
				err = newErr(ErrCodeOutOfBounds, bp.msg)
				return
			}
			panic(r)
		}
	}()
	if len(data) < 192 {
		return nil, newErr(ErrCodeBadHeader, "file too small for QZDB header")
	}
	s := &Snapshot{data: data, release: release, groupIndex: groupIndex}

	if err := s.parseHeader(); err != nil {
		return nil, err
	}
	if err := s.parseRowSchema(); err != nil {
		return nil, err
	}
	if err := s.parseGroups(); err != nil {
		return nil, err
	}
	if err := s.parseMetadata(); err != nil {
		return nil, err
	}
	if verifyCrc {
		if !s.verifyCrcNow() {
			return nil, newErr(ErrCodeCorrupted,
				fmt.Sprintf("crc32 checksum mismatch: stored=0x%08x calculated=0x%08x", s.storedCrc, s.canonicalCrc()))
		}
	}
	if err := s.parsePools(); err != nil {
		return nil, err
	}
	// M3：按组条目数自适应容量（小库 4~32 KB，大库封顶 256K 槽 = 2 MB），避免小库/热更新无条件分配 2 MB。
	cacheCap := uint32(1 << 18)
	if s.groupIndex >= 0 && s.groupIndex < len(s.groupEntryCounts) {
		ec := s.groupEntryCounts[s.groupIndex]
		if ec < cacheCap {
			c := uint32(256)
			for c < ec && c < cacheCap {
				c <<= 1
			}
			cacheCap = c
		}
	}
	s.geoCache = newGeoCache(cacheCap)
	return s, nil
}

func (s *Snapshot) parseHeader() error {
	d := s.data
	if string(d[:4]) != "QZDB" {
		return newErr(ErrCodeBadMagic, "invalid magic, expected QZDB")
	}
	if d[4] != 1 {
		return newErr(ErrCodeUnsupported,
			fmt.Sprintf("unsupported format version: %d (only version 1 is supported)", d[4]))
	}
	// VersionMask（偏移 6）：one-hot 版本位掩码，判定档次的权威信号
	s.versionMask = safeReadU16(d, 6)

	s.flags = safeReadU16(d, 8)
	s.hasV4 = s.flags&1 != 0
	s.hasV6 = s.flags&2 != 0
	s.v4Node24 = s.flags&0x10 != 0
	s.v6Node24 = s.flags&0x20 != 0

	s.v6JumpBits = int(d[11])
	if s.v6JumpBits == 0 {
		s.v6JumpBits = 16
	}
	if s.v6JumpBits < 8 || s.v6JumpBits > 20 {
		return newErr(ErrCodeInvalidParam, fmt.Sprintf("v6JumpBits out of range [8,20]: %d", s.v6JumpBits))
	}
	s.poolCount = int(d[12])
	s.poolIdxSize = int(d[13])
	if s.poolIdxSize != 2 && s.poolIdxSize != 3 {
		return newErr(ErrCodeInvalidParam, fmt.Sprintf("poolIdxSize must be 2 or 3, got %d", s.poolIdxSize))
	}
	s.rowCount = uint64(safeReadU32(d, 20))
	s.offRowSchema = safeReadU64(d, 40)
	s.offGroupSchema = safeReadU64(d, 48)
	s.offV4Jump = safeReadU64(d, 64)
	s.offV4Nodes = safeReadU64(d, 72)
	s.offV6Jump = safeReadU64(d, 80)
	s.offV6Nodes = safeReadU64(d, 88)
	s.offIPRow = safeReadU64(d, 96)
	s.offGeoEntries = safeReadU64(d, 104)
	s.offPools = safeReadU64(d, 136)
	s.offMeta = safeReadU64(d, 144)
	s.v4NodeCount = safeReadU32(d, 152)
	s.v6NodeCount = safeReadU32(d, 156)
	rs := int(safeReadU32(d, 160))
	if rs < 1 || rs > 64 {
		return newErr(ErrCodeInvalidParam, fmt.Sprintf("ipRowSize out of range [1,64]: %d", rs))
	}
	s.ipRowSize = rs
	gc := int(safeReadU32(d, 164))
	if gc < 1 || gc > 255 {
		return newErr(ErrCodeInvalidParam, fmt.Sprintf("geoEntryGroupCount out of range [1,255]: %d", gc))
	}
	s.geoEntryGroupCount = gc
	s.storedCrc = safeReadU32(d, 16)

	// ---- Section 边界校验（Fail-Closed）----
	// 头部里的 section 偏移全部来自文件、可被伪造。若不在此处一次性验证，
	// 越界只会在查询期 trie 游走时才暴露成 panic，直接击穿调用方进程。
	// 这里提前把「偏移 + 该 section 最小必需长度」与文件长度比对，
	// 校验通过后查询热路径即可无判界地直接寻址。
	dataLen := uint64(len(d))
	checkOffset := func(offset, required uint64, field string) error {
		if offset > math.MaxUint64-required { // 加法回绕防护
			return newErr(ErrCodeOutOfBounds, fmt.Sprintf("offset overflow at %s", field))
		}
		if end := offset + required; end > dataLen {
			return newErr(ErrCodeOutOfBounds,
				fmt.Sprintf("section %s out of bounds (need %d, have %d)", field, end, dataLen))
		}
		return nil
	}
	v4NodeSize, v6NodeSize := uint64(8), uint64(8)
	if s.v4Node24 {
		v4NodeSize = 6
	}
	if s.v6Node24 {
		v6NodeSize = 6
	}
	for _, c := range []struct {
		off, need uint64
		name      string
		optional  bool
	}{
		{s.offV4Jump, 65536 * 4, "off_v4_jump", false},
		{s.offV4Nodes, uint64(s.v4NodeCount) * v4NodeSize, "off_v4_nodes", false},
		{s.offV6Jump, uint64(1) << uint(s.v6JumpBits) * 4, "off_v6_jump", false},
		{s.offV6Nodes, uint64(s.v6NodeCount) * v6NodeSize, "off_v6_nodes", false},
		{s.offIPRow, s.rowCount * uint64(s.ipRowSize), "off_ip_row", false},
		{s.offGeoEntries, 16, "off_geo_entries", true},
		{s.offPools, 4, "off_pools", true},
		{s.offMeta, 4, "off_meta", true},
		{s.offGroupSchema, 2, "off_group_schema", true},
		{s.offRowSchema, 1, "off_row_schema", true},
	} {
		if c.optional && c.off == 0 {
			continue
		}
		if err := checkOffset(c.off, c.need, c.name); err != nil {
			return err
		}
	}
	return nil
}

func (s *Snapshot) parseRowSchema() error {
	s.rowGeoWidth, s.rowAsnWidth, s.rowUsageWidth = 3, 3, 0
	s.rowGeoOffset, s.rowAsnOffset, s.rowUsageOffset = 0, 3, 6
	if s.offRowSchema <= 0 {
		return nil
	}
	d := s.data
	sp := s.offRowSchema
	if sp > uint64(len(d)) || uint64(len(d))-sp < 4 {
		return newErr(ErrCodeOutOfBounds, "row_schema header out of bounds")
	}
	fCount := int(d[sp])
	stride := int(d[sp+1])
	if fCount < 1 || fCount > 8 {
		return newErr(ErrCodeCorrupted, "invalid row_schema field count")
	}
	if stride != s.ipRowSize {
		return newErr(ErrCodeCorrupted, "row_schema stride does not match ip_row_size")
	}
	need := uint64(fCount) * 4
	if uint64(len(d))-sp < 4+need {
		return newErr(ErrCodeOutOfBounds, "row_schema fields truncated")
	}
	geoW, asnW, usageW := 0, 0, 0
	geoOff, asnOff, usageOff := 0, 0, 0
	var seenMask uint8
	var used [64]bool
	wpos := sp + 4
	for i := 0; i < fCount; i++ {
		fid := int(d[wpos])
		w := int(d[wpos+1])
		foff := int(d[wpos+2])
		if w < 1 || w > 4 || foff+w > stride {
			return newErr(ErrCodeCorrupted, "invalid row_schema field width or offset")
		}
		for b := foff; b < foff+w; b++ {
			if used[b] {
				return newErr(ErrCodeCorrupted, "overlapping row_schema field intervals")
			}
			used[b] = true
		}
		if fid < 8 {
			bit := uint8(1) << uint(fid)
			if seenMask&bit != 0 {
				return newErr(ErrCodeCorrupted, "duplicate row_schema field id")
			}
			seenMask |= bit
		}
		switch fid {
		case 0:
			geoW = w
			geoOff = foff
		case 1:
			asnW = w
			asnOff = foff
		case 2:
			usageW = w
			usageOff = foff
		}
		wpos += 4
	}
	if geoW <= 0 {
		return newErr(ErrCodeCorrupted, "row_schema missing geo field")
	}
	s.rowGeoWidth, s.rowAsnWidth, s.rowUsageWidth = geoW, asnW, usageW
	s.rowGeoOffset, s.rowAsnOffset, s.rowUsageOffset = geoOff, asnOff, usageOff
	return nil
}

func (s *Snapshot) parseGroups() error {
	d := s.data
	headerGeoOffsets := [4]uint64{}
	for i := 0; i < 4; i++ {
		headerGeoOffsets[i] = s.readU48(uint64(168 + i*6))
	}
	if s.offGeoEntries <= 0 {
		return newErr(ErrCodeCorrupted, "missing geo_entries section")
	}
	gmOff := s.offGeoEntries
	if gmOff+1 > uint64(len(d)) {
		return newErr(ErrCodeCorrupted, "group metadata table out of bounds")
	}
	tableGroups := int(d[gmOff])
	gmOff++
	groups := tableGroups
	groups = min(groups, s.geoEntryGroupCount)
	groups = min(groups, 4)
	if groups < 1 {
		return newErr(ErrCodeCorrupted, "group metadata table groupCount is 0")
	}
	if gmOff+uint64(groups)*7 > uint64(len(d)) {
		return newErr(ErrCodeCorrupted, "group metadata table truncated")
	}
	s.actualGroups = groups
	s.groupFieldCounts = make([]int, groups)
	s.groupEntryCounts = make([]uint32, groups)
	s.groupDimMasks = make([]uint16, groups)
	s.groupEntryOffsets = make([]uint64, groups)
	s.groupStrides = make([]int, groups)
	s.groupFieldWidths = make([][]int, groups)
	s.groupFieldOffsets = make([][]int, groups)
	s.groupFieldNative = make([][]bool, groups)
	s.groupFieldNativeType = make([][]int, groups)
	s.groupIds = make([]uint16, groups)

	for gi := 0; gi < groups; gi++ {
		s.groupFieldCounts[gi] = int(d[gmOff])
		gmOff++
		s.groupEntryCounts[gi] = safeReadU32(d, gmOff)
		gmOff += 4
		s.groupDimMasks[gi] = safeReadU16(d, gmOff)
		gmOff += 2
		s.groupEntryOffsets[gi] = s.offGeoEntries + headerGeoOffsets[gi]
	}
	if s.groupIndex < 0 || s.groupIndex >= groups {
		return newErr(ErrCodeInvalidParam,
			fmt.Sprintf("groupIndex out of range [0,%d]: %d", groups-1, s.groupIndex))
	}

	if err := s.parseGroupSchema(groups); err != nil {
		return err
	}
	// 关键不变量对齐 + §9.4 默认布局兜底 + 段边界校验：
	// 使 len(widths/offsets/native/natTypes) == groupFieldCounts[g] 恒成立，热路径无需逐次判界。
	dataLen := uint64(len(d))
	for g := 0; g < groups; g++ {
		fc := s.groupFieldCounts[g]
		if s.groupStrides[g] == 0 || len(s.groupFieldWidths[g]) != fc ||
			len(s.groupFieldOffsets[g]) != fc || len(s.groupFieldNative[g]) != fc ||
			len(s.groupFieldNativeType[g]) != fc {
			s.groupStrides[g] = fc * s.poolIdxSize
			widths := make([]int, fc)
			offsets := make([]int, fc)
			for i := 0; i < fc; i++ {
				widths[i] = s.poolIdxSize
				offsets[i] = i * s.poolIdxSize
			}
			s.groupFieldWidths[g] = widths
			s.groupFieldOffsets[g] = offsets
			s.groupFieldNative[g] = make([]bool, fc)
			s.groupFieldNativeType[g] = make([]int, fc)
		}
		if s.groupEntryCounts[g] > 0 && s.groupStrides[g] > 0 {
			cnt := uint64(s.groupEntryCounts[g])
			stride := uint64(s.groupStrides[g])
			base := s.groupEntryOffsets[g]
			if base > dataLen || cnt > (dataLen-base)/stride {
				return newErr(ErrCodeOutOfBounds,
					fmt.Sprintf("section group_%d_entries out of bounds (off=%d, count=%d, stride=%d, size=%d)", g, base, cnt, stride, dataLen))
			}
		}
	}
	return nil
}

func (s *Snapshot) parseGroupSchema(groups int) error {
	d := s.data
	if s.offGroupSchema == 0 {
		return nil
	}
	if s.offGroupSchema+2 > uint64(len(d)) {
		return newErr(ErrCodeCorrupted, "group schema header is out of bounds")
	}
	sp := s.offGroupSchema
	gsGroupCount := int(safeReadU16(d, sp))
	sp += 2
	if gsGroupCount < groups {
		return newErr(ErrCodeCorrupted, fmt.Sprintf("group schema covers %d groups, metadata declares %d", gsGroupCount, groups))
	}
	maxGs := min(gsGroupCount, groups)
	maxInt := uint64(^uint(0) >> 1)
	for gi := 0; gi < maxGs; gi++ {
		if sp+16 > uint64(len(d)) {
			return newErr(ErrCodeCorrupted, "group schema is truncated")
		}
		s.groupIds[gi] = safeReadU16(d, sp)
		sp += 2
		fldCount := int(safeReadU16(d, sp))
		sp += 2
		sp += 4
		strideU := uint64(safeReadU32(d, sp))
		sp += 4
		sp += 4
		if fldCount < 1 || fldCount > 255 || sp+uint64(fldCount)*12 > uint64(len(d)) {
			return newErr(ErrCodeCorrupted, fmt.Sprintf("invalid group schema field count for group %d: %d", gi, fldCount))
		}
		if fldCount != s.groupFieldCounts[gi] {
			return newErr(ErrCodeCorrupted, fmt.Sprintf("group schema fieldCount %d != metadata fieldCount %d for group %d", fldCount, s.groupFieldCounts[gi], gi))
		}
		if strideU < 1 || strideU > 4096 || strideU > maxInt || strideU > uint64(len(d)) {
			return newErr(ErrCodeCorrupted, fmt.Sprintf("invalid group schema stride for group %d: %d", gi, strideU))
		}
		widths := make([]int, fldCount)
		offsets := make([]int, fldCount)
		natives := make([]bool, fldCount)
		natTypes := make([]int, fldCount)
		for fi := 0; fi < fldCount; fi++ {
			sp += 2
			width := int(d[sp])
			sp++
			flags := d[sp]
			sp++
			offsetU := uint64(safeReadU32(d, sp))
			sp += 4
			sp += 4
			nativeField := flags&0x01 != 0
			nativeType := int((flags >> 1) & 0x03)
			validWidth := false
			if nativeField {
				validWidth = nativeType == 0 && width >= 1 && width <= 4 ||
					nativeType == 1 && (width == 4 || width == 8)
			} else {
				validWidth = width >= 1 && width <= 4
			}
			if !validWidth || offsetU > maxInt || offsetU+uint64(width) > strideU {
				return newErr(ErrCodeCorrupted,
					fmt.Sprintf("invalid group schema field %d/%d width/offset: %d/%d", gi, fi, width, offsetU))
			}
			natives[fi] = nativeField
			natTypes[fi] = nativeType
			widths[fi] = width
			offsets[fi] = int(offsetU)
		}
		s.groupStrides[gi] = int(strideU)
		s.groupFieldWidths[gi] = widths
		s.groupFieldOffsets[gi] = offsets
		s.groupFieldNative[gi] = natives
		s.groupFieldNativeType[gi] = natTypes
	}
	return nil
}

// parseMetadata 读取 Metadata TLV 与字段名、版本、edition、构建日期推算。
func (s *Snapshot) parseMetadata() error {
	d := s.data
	var metaVersion, metaDesc, metaPrimary string
	var metaDataMonth, metaScope string // v2.4：TLV type=5/6（FORMAT §8.2 权威）
	var metaFields []string
	if s.flags&4 != 0 && s.offMeta > 0 && s.offMeta+4 <= uint64(len(d)) {
		cursor := s.offMeta
		size := uint64(len(d))
		for cursor+4 <= size {
			t := d[cursor]
			length := uint64(safeReadU16(d, cursor+2))
			if t == 0 || length == 0 {
				break
			}
			// 伪造的 TLV 可以声明一个越过 EOF 的长度；直接停止遍历
			if length > size-(cursor+4) {
				break
			}
			val := string(d[cursor+4 : cursor+4+length])
			switch t {
			case 1:
				metaVersion = val
			case 2:
				metaFields = splitFieldNames(val)
			case 3:
				metaDesc = val
			case 4:
				metaPrimary = val
			case 5:
				metaDataMonth = val // v2.4：数据期号（权威）
			case 6:
				metaScope = val // v2.4：数据覆盖范围（权威）
			}
			cursor += 4 + length
		}
	}
	s.version = metaVersion
	s.description = metaDesc

	gi := s.groupIndex
	if gi < 0 || gi >= len(s.groupFieldCounts) {
		gi = 0
	}

	// --- edition：先用本组自己的掩码，再回落到文件级掩码 -----------------------
	mask := s.versionMask
	if gi < len(s.groupIds) && s.groupIds[gi] != 0 {
		mask = s.groupIds[gi]
	}
	edition := EditionFromMask(mask)
	editionSource := EditionSourceVersionMask
	if edition == "" {
		edition = strings.TrimSpace(metaPrimary)
		if edition == "" {
			var tokens []string
			for _, tok := range strings.Split(metaVersion, ",") {
				if tok = strings.TrimSpace(tok); tok != "" {
					tokens = append(tokens, tok)
				}
			}
			if len(tokens) == 1 {
				edition = tokens[0]
			}
		}
		if edition != "" {
			editionSource = EditionSourceMetadata
		}
	}
	if edition == "" {
		if edition = editionByFieldCount[s.groupFieldCounts[gi]]; edition != "" {
			editionSource = EditionSourceInferred
		} else {
			editionSource = EditionSourceUnknown
		}
	}
	s.edition = edition
	s.editionSource = editionSource

	// --- 字段名：按组派生（对齐 Python/C#/Java/Rust/Node/PHP 的 per-group 设计）----
	// 每个 group 基于自身 fieldCount 独立走 元数据→canonical→synthetic 回退；
	// 读取组的名字与派生源保持与旧单组实现逐字节一致。
	s.groupFieldNames = make([][]string, s.actualGroups)
	groupFieldNamesSource := make([]string, s.actualGroups)
	for g := 0; g < s.actualGroups; g++ {
		s.groupFieldNames[g], groupFieldNamesSource[g] = s.deriveGroupFieldNames(g, metaFields, edition)
	}
	s.fieldNames = s.groupFieldNames[gi]
	s.fieldNamesSource = groupFieldNamesSource[gi]
	s.normalizedMap = buildNormalizedMap(s.fieldNames)
	s.numericFlags = make([]bool, len(s.fieldNames))
	for i, n := range s.fieldNames {
		s.numericFlags[i] = isNumericFieldName(n)
	}

	// 维度掩码兜底：看**各组自己**的字段名里有没有 asn。fieldId 只是槽位序号
	// （0..N-1），不带任何跨档语义，绝不可用来判定维度。旧实现用读取组单一的
	// normalizedMap 给所有组推断——多组 geo/asn 混合文件会跨组误判。
	for g := 0; g < s.actualGroups; g++ {
		if s.groupDimMasks[g] != 0 {
			continue
		}
		hasAsn := false
		for _, name := range s.groupFieldNames[g] {
			if normalizeKey(name) == "asn" {
				hasAsn = true
				break
			}
		}
		if hasAsn {
			s.groupDimMasks[g] = 0x02
		} else {
			s.groupDimMasks[g] = 0x01
		}
	}

	// 数据期号 / 覆盖范围（FORMAT §8.2）：Metadata TLV type=5(data_month)、
	// type=6(scope) 为权威来源；Header BuildDate（offset 32，yyyyMMdd）仅作回落，
	// buildTimeStr 始终取自 BuildDate。
	buildDate := safeReadU32(d, 32)
	if metaDataMonth != "" {
		s.dataMonth = metaDataMonth
	} else if buildDate > 0 {
		s.dataMonth = fmt.Sprintf("%04d-%02d", buildDate/10000, (buildDate/100)%100)
	}
	if buildDate > 0 {
		y := buildDate / 10000
		m := (buildDate / 100) % 100
		dd := buildDate % 100
		s.buildTimeStr = fmt.Sprintf("%04d-%02d-%02d", y, m, dd)
	}
	s.scope = metaScope
	return nil
}

func splitFieldNames(raw string) []string {
	s := strings.TrimSpace(raw)
	if s == "" {
		return nil
	}
	parts := strings.Split(s, "|")
	if len(parts) == 1 {
		parts = strings.Split(s, ",")
	}
	for i := range parts {
		parts[i] = strings.TrimSpace(parts[i])
	}
	return parts
}

func (s *Snapshot) parsePools() error {
	groupCount := s.actualGroups
	s.groupPools = make([][][]string, groupCount)
	if s.offPools <= 0 {
		for g := 0; g < groupCount; g++ {
			fc := s.groupFieldCounts[g]
			s.groupPools[g] = make([][]string, fc)
			for f := 0; f < fc; f++ {
				s.groupPools[g][f] = []string{}
			}
		}
		return nil
	}
	d := s.data
	poolCursor := s.offPools
	poolEnd := s.offMeta
	if poolEnd <= 0 {
		poolEnd = uint64(len(d))
	}
	const maxPoolCount = 1 << 24
	for g := 0; g < groupCount; g++ {
		fc := s.groupFieldCounts[g]
		list := make([][]string, fc)
		natives := s.groupFieldNative[g]
		for f := 0; f < fc; f++ {
			if natives != nil && f < len(natives) && natives[f] {
				list[f] = []string{}
				continue
			}
			if poolCursor+4 > poolEnd {
				return newErr(ErrCodeCorrupted, fmt.Sprintf("string pool %d/%d header exceeds POOLS section", g, f))
			}
			count := safeReadU32(d, poolCursor)
			poolCursor += 4
			if s.offRowSchema > 0 {
				poolCursor += 4
			}
			if count > maxPoolCount {
				return newErr(ErrCodeCorrupted, fmt.Sprintf("string pool %d/%d count %d exceeds limit", g, f, count))
			}
			if count == 0 {
				list[f] = []string{}
				continue
			}
			if poolCursor+uint64(count+1)*4 > poolEnd {
				return newErr(ErrCodeCorrupted, fmt.Sprintf("string pool %d/%d offset table exceeds POOLS section", g, f))
			}
			offsets := make([]uint32, count+1)
			for o := range offsets {
				offsets[o] = safeReadU32(d, poolCursor)
				poolCursor += 4
			}
			// 偏移表是累积结构：offsets[i+1] >= offsets[i]，末项为字符串区总字节数。
			// 单调性必须强制校验 —— 仅判断 segEnd <= len(d) 时，伪造表可让每一项都横跨
			// 整个 section，count 段 × section 长度会放大成 GB 级 string 拷贝（实测同类
			// 构造在 Java 上达 7.2 GB → OOM）。加上 start >= prevEnd && end <= tail 后，
			// 各段互不重叠且落在 [0, tail]，总拷贝量必 <= tail <= avail。
			strBase := poolCursor
			if poolEnd > uint64(len(d)) {
				poolEnd = uint64(len(d))
			}
			if strBase > poolEnd {
				return newErr(ErrCodeCorrupted, fmt.Sprintf("string pool %d/%d data start exceeds POOLS section", g, f))
			}
			avail := poolEnd - strBase
			tail := uint64(offsets[count])
			if tail > avail {
				return newErr(ErrCodeCorrupted, fmt.Sprintf("string pool tail %d exceeds available %d", tail, avail))
			}
			strs := make([]string, count)
			var arena []byte
			if tail > 0 {
				arena = make([]byte, tail)
				copy(arena, d[strBase:strBase+tail])
			}
			isUsage := g < len(s.groupFieldNames) && f < len(s.groupFieldNames[g]) && normalizeKey(s.groupFieldNames[g][f]) == "usagetype"
			var prevEnd uint32
			for idx := uint32(0); idx < count; idx++ {
				start := offsets[idx]
				end := offsets[idx+1]
				if start < prevEnd || end < start || uint64(end) > tail {
					return newErr(ErrCodeCorrupted, fmt.Sprintf("invalid string pool offsets [%d, %d] (prev=%d, tail=%d)", start, end, prevEnd, tail))
				}
				prevEnd = end
				if end > start {
					// arena 为 Go 堆上独立 []byte（不依赖 mmap），unsafe.String 零拷贝共享且 GC 安全。
					v := unsafe.String(&arena[start], end-start)
					if isUsage && v == "Unknown" {
						v = ""
					}
					strs[idx] = v
				}
			}
			poolCursor = strBase + tail
			list[f] = strs
		}
		s.groupPools[g] = list
	}
	return nil
}

// ---------- CRC32（canonical：偏移 16~19 填 0） ----------

func (s *Snapshot) computeCanonicalCrc() uint32 {
	d := s.data
	crc := crc32.Update(0, crc32.IEEETable, d[:16])
	crc = crc32.Update(crc, crc32.IEEETable, []byte{0, 0, 0, 0})
	crc = crc32.Update(crc, crc32.IEEETable, d[20:])
	return crc
}

// canonicalCrc 延迟计算一次 canonical CRC 并缓存在值字段 crcVal 中。
// 不再用 sync.OnceValue(s.computeCanonicalCrc) 存闭包，避免 Snapshot -> closure -> Snapshot
// 自引用环导致 verifyCrc=false 时 GC 无法触发 finalizer 释放 mmap。
func (s *Snapshot) canonicalCrc() uint32 {
	s.crcOnce.Do(func() {
		s.crcVal = s.computeCanonicalCrc()
	})
	return s.crcVal
}

func (s *Snapshot) verifyCrcNow() bool {
	return s.canonicalCrc() == s.storedCrc
}

// Warmup 主动触碰跳表与节点内存页（按 4096 字节步长），消除冷页在首查时的抖动。
func (s *Snapshot) Warmup() {
	d := s.data
	if len(d) == 0 {
		return
	}
	const pageSize = 4096
	var touchSum byte
	if s.hasV4 && s.offV4Jump > 0 {
		start := s.offV4Jump
		end := start + 65536*4
		if end > uint64(len(d)) {
			end = uint64(len(d))
		}
		for p := start; p < end; p += pageSize {
			touchSum ^= d[p]
		}
		if s.v4NodeCount > 0 && s.offV4Nodes > 0 {
			nodeSize := uint64(8)
			if s.v4Node24 {
				nodeSize = 6
			}
			nStart := s.offV4Nodes
			nEnd := nStart + uint64(s.v4NodeCount)*nodeSize
			if nEnd > uint64(len(d)) {
				nEnd = uint64(len(d))
			}
			for p := nStart; p < nEnd; p += pageSize {
				touchSum ^= d[p]
			}
		}
	}
	if s.hasV6 && s.offV6Jump > 0 {
		start := s.offV6Jump
		end := start + (uint64(1)<<uint(s.v6JumpBits))*4
		if end > uint64(len(d)) {
			end = uint64(len(d))
		}
		for p := start; p < end; p += pageSize {
			touchSum ^= d[p]
		}
		if s.v6NodeCount > 0 && s.offV6Nodes > 0 {
			nodeSize := uint64(8)
			if s.v6Node24 {
				nodeSize = 6
			}
			nStart := s.offV6Nodes
			nEnd := nStart + uint64(s.v6NodeCount)*nodeSize
			if nEnd > uint64(len(d)) {
				nEnd = uint64(len(d))
			}
			for p := nStart; p < nEnd; p += pageSize {
				touchSum ^= d[p]
			}
		}
	}
	atomic.StoreUint64(&warmupDrain, uint64(touchSum))
}

func (s *Snapshot) fileHashHex() string {
	return fmt.Sprintf("%08x", s.canonicalCrc())
}

// ---------- Trie 遍历（返回已剥离哨兵位的 row_id） ----------

func (s *Snapshot) readV4Child(idx uint32, bit uint32) uint32 {
	if idx >= s.v4NodeCount {
		return 0
	}
	d := s.data
	if s.v4Node24 {
		off := s.offV4Nodes + uint64(idx)*6 + uint64(bit)*3
		return uint32(d[off]) | uint32(d[off+1])<<8 | uint32(d[off+2])<<16
	}
	// 查询热路径：off 落在 parseHeader 已校验的 [offV4Nodes, offV4Nodes+v4NodeCount*8) 区间内，
	// 直接无判界寻址（load-time 校验已覆盖边界，无需 safeRead 的 panic 哨兵）。
	off := s.offV4Nodes + uint64(idx)*8 + uint64(bit)*4
	return binary.LittleEndian.Uint32(d[off:])
}

func (s *Snapshot) readV6Child(idx uint32, bit uint32) uint32 {
	if idx >= s.v6NodeCount {
		return 0
	}
	d := s.data
	if s.v6Node24 {
		off := s.offV6Nodes + uint64(idx)*6 + uint64(bit)*3
		return uint32(d[off]) | uint32(d[off+1])<<8 | uint32(d[off+2])<<16
	}
	// 查询热路径：off 落在 parseHeader 已校验的 [offV6Nodes, offV6Nodes+v6NodeCount*8) 区间内，
	// 直接无判界寻址（load-time 校验已覆盖边界，无需 safeRead 的 panic 哨兵）。
	off := s.offV6Nodes + uint64(idx)*8 + uint64(bit)*4
	return binary.LittleEndian.Uint32(d[off:])
}

// use24BitNode 判断当前 IP 版本是否使用 24 位紧凑节点。
func (s *Snapshot) use24BitNode(v4 bool) bool {
	return (s.v4Node24 && v4) || (s.v6Node24 && !v4)
}

// nodeMask 返回当前节点类型的哨兵剥离掩码。
func (s *Snapshot) nodeMask(v4 bool) uint32 {
	if s.use24BitNode(v4) {
		return SENTINEL_MASK_24
	}
	return SENTINEL_MASK_31
}

// isLeaf 判断子节点指针是否为叶子（携带哨兵位）。
func (s *Snapshot) isLeaf(child uint32, v4 bool) bool {
	if s.use24BitNode(v4) {
		return child&0x800000 != 0
	}
	return child&SENTINEL != 0
}

// leafValue 从叶子指针提取 row_id。
func (s *Snapshot) leafValue(child uint32, v4 bool) uint32 {
	if s.use24BitNode(v4) {
		return child & SENTINEL_MASK_24
	}
	return child & SENTINEL_MASK_31
}

func (s *Snapshot) trieWalkV4(ip uint32) (uint32, error) {
	if !s.hasV4 || s.offV4Jump <= 0 {
		return 0, nil
	}
	// ip>>16 范围 [0, 2^16)，索引落在 parseHeader 已校验的 [offV4Jump, offV4Jump+65536*4) 内，直接寻址。
	d := s.data
	ptr := binary.LittleEndian.Uint32(d[s.offV4Jump+uint64(ip>>16)*4:])
	if ptr == 0 {
		runtime.KeepAlive(s)
		return 0, nil
	}
	if ptr&SENTINEL != 0 {
		runtime.KeepAlive(s)
		return ptr & SENTINEL_MASK_31, nil
	}
	idx := ptr & SENTINEL_MASK_31
	suffix := (ip & 0xFFFF) << 16
	nodeCount := s.v4NodeCount
	offNodes := s.offV4Nodes
	if s.v4Node24 {
		for steps := 0; steps < maxTrieWalkSteps; steps++ {
			if idx >= nodeCount {
				runtime.KeepAlive(s)
				return 0, nil
			}
			off := offNodes + uint64(idx)*6 + uint64((suffix>>31)&1)*3
			child := uint32(d[off]) | uint32(d[off+1])<<8 | uint32(d[off+2])<<16
			if child == 0 {
				runtime.KeepAlive(s)
				return 0, nil
			}
			if child&0x800000 != 0 {
				runtime.KeepAlive(s)
				return child & SENTINEL_MASK_24, nil
			}
			idx = child & SENTINEL_MASK_24
			suffix <<= 1
		}
		runtime.KeepAlive(s)
		return 0, ErrCorrupted
	}
	for steps := 0; steps < maxTrieWalkSteps; steps++ {
		if idx >= nodeCount {
			runtime.KeepAlive(s)
			return 0, nil
		}
		off := offNodes + uint64(idx)*8 + uint64((suffix>>31)&1)*4
		child := binary.LittleEndian.Uint32(d[off:])
		if child == 0 {
			runtime.KeepAlive(s)
			return 0, nil
		}
		if child&SENTINEL != 0 {
			runtime.KeepAlive(s)
			return child & SENTINEL_MASK_31, nil
		}
		idx = child & SENTINEL_MASK_31
		suffix <<= 1
	}
	runtime.KeepAlive(s)
	return 0, ErrCorrupted
}

func (s *Snapshot) trieWalkV6(ip [16]byte) (uint32, error) {
	if !s.hasV6 || s.offV6Jump <= 0 {
		return 0, nil
	}
	// readV6Prefix 范围 [0, 2^v6JumpBits)，索引落在 parseHeader 已校验的 [offV6Jump, offV6Jump+(1<<bits)*4) 内，直接寻址。
	d := s.data
	ptr := binary.LittleEndian.Uint32(d[s.offV6Jump+uint64(readV6Prefix(ip, s.v6JumpBits))*4:])
	if ptr == 0 {
		runtime.KeepAlive(s)
		return 0, nil
	}
	if ptr&SENTINEL != 0 {
		runtime.KeepAlive(s)
		return ptr & SENTINEL_MASK_31, nil
	}
	idx := ptr & SENTINEL_MASK_31
	nodeCount := s.v6NodeCount
	offNodes := s.offV6Nodes
	if s.v6Node24 {
		for depth := s.v6JumpBits; depth < 128; depth++ {
			if idx >= nodeCount {
				runtime.KeepAlive(s)
				return 0, nil
			}
			bit := uint32((ip[depth>>3] >> (7 - uint(depth&7))) & 1)
			off := offNodes + uint64(idx)*6 + uint64(bit)*3
			child := uint32(d[off]) | uint32(d[off+1])<<8 | uint32(d[off+2])<<16
			if child == 0 {
				runtime.KeepAlive(s)
				return 0, nil
			}
			if child&0x800000 != 0 {
				runtime.KeepAlive(s)
				return child & SENTINEL_MASK_24, nil
			}
			idx = child & SENTINEL_MASK_24
		}
		runtime.KeepAlive(s)
		return 0, ErrCorrupted
	}
	for depth := s.v6JumpBits; depth < 128; depth++ {
		if idx >= nodeCount {
			runtime.KeepAlive(s)
			return 0, nil
		}
		bit := uint32((ip[depth>>3] >> (7 - uint(depth&7))) & 1)
		off := offNodes + uint64(idx)*8 + uint64(bit)*4
		child := binary.LittleEndian.Uint32(d[off:])
		if child == 0 {
			runtime.KeepAlive(s)
			return 0, nil
		}
		if child&SENTINEL != 0 {
			runtime.KeepAlive(s)
			return child & SENTINEL_MASK_31, nil
		}
		idx = child & SENTINEL_MASK_31
	}
	// 128 位全部消费完仍未命中叶子：合法 Patricia 树最后一层必然以叶子
	// 或空子结束，走到这里说明链路退化/畸形，按 V4 同款语义 fail-closed。
	runtime.KeepAlive(s)
	return 0, ErrCorrupted
}

// readV6Prefix 提取 IPv6 地址高 bits 位作为跳表索引（v6JumpBits 恒在 [8, 20]）。
func readV6Prefix(ip [16]byte, bits int) int {
	if bits <= 0 || bits > 32 {
		return 0
	}
	hi32 := uint32(ip[0])<<24 | uint32(ip[1])<<16 | uint32(ip[2])<<8 | uint32(ip[3])
	return int(hi32 >> (32 - bits))
}

// ---------- IPRow / GeoEntry 解析 ----------

func (s *Snapshot) readIPRow(rowID uint32) (uint32, uint32, uint32) {
	if rowID == 0 || uint64(rowID) >= s.rowCount {
		return 0, 0, 0
	}
	off := s.offIPRow + uint64(rowID)*uint64(s.ipRowSize)
	if s.offRowSchema > 0 {
		geoID := s.readUintWidth(off+uint64(s.rowGeoOffset), s.rowGeoWidth)
		asnID := uint32(0)
		usageID := uint32(0)
		if s.rowAsnWidth > 0 {
			asnID = s.readUintWidth(off+uint64(s.rowAsnOffset), s.rowAsnWidth)
		}
		if s.rowUsageWidth > 0 {
			usageID = s.readUintWidth(off+uint64(s.rowUsageOffset), s.rowUsageWidth)
		}
		return geoID, asnID, usageID
	}
	// 无 ROW_SCHEMA 的旧布局固定读 geo24+asn24(+usage24)，可能超出 ipRowSize；
	// 畸形文件把 IPRow 段贴到 EOF 时，查询期 readU24 会越界 panic 击穿调用方
	// （加载期 recover 管不到查询期）。此处先判界，越界按未命中处理。
	need := uint64(6)
	if s.ipRowSize >= 9 {
		need = 9
	}
	if off > uint64(len(s.data)) || uint64(len(s.data))-off < need {
		return 0, 0, 0
	}
	geoID := s.readU24(off)
	asnID := s.readU24(off + 3)
	usageID := uint32(0)
	if s.ipRowSize >= 9 {
		usageID = s.readU24(off + 6)
	}
	return geoID, asnID, usageID
}

// extractGeoInfo 解包一行 GeoEntry（全集），含 per-snapshot 无锁缓存。
// extractGeoInfo 以 entryId 为解码缓存键（与 Java/C#/Node 语义一致）：
// 同一 GeoEntry 被 N 个相邻 CIDR row 共享是常态，rowID 键会把同一 entry
// 重复解码 N 次占 N 个槽；entryId 键只解码一次占一个槽，命中率更高。
// cloneGeoInfo 返回独立 Values 副本，防止调用方改写污染共享缓存；
// FieldNames 为全库共享 schema 元数据（与快照同源），只读元数据零拷贝共享。
// 热路径分配预算：每命中 2 次（结构体 + Values），见 TestBatchZeroAllocHotPath。
func cloneGeoInfo(g *GeoInfo) *GeoInfo {
	if g == nil {
		return nil
	}
	return &GeoInfo{
		FieldNames: g.FieldNames,
		Values:     slices.Clone(g.Values),
		normMap:    g.normMap,
		numeric:    g.numeric,
		pipe:       g.pipe,
		cacheKey:   g.cacheKey,
	}
}

// getOrDecodeGeoInfo 返回缓存中的只读 *GeoInfo（不克隆，未命中时解码并写回 geoCache）。
// 调用方不得修改返回值的字段切片；面向内部只读投影（FindFields）与 extractGeoInfo 复用。
func (s *Snapshot) getOrDecodeGeoInfo(rowID uint32) *GeoInfo {
	if rowID == 0 {
		return nil
	}
	entryID, entryOff, fc, ok := s.resolveEntry(rowID)
	if !ok {
		return nil
	}
	if g := s.geoCache.get(entryID); g != nil {
		return g
	}
	g := s.computeGeoInfoEntry(entryID, entryOff, fc)
	if g != nil {
		s.geoCache.put(entryID, g)
	}
	return g
}

func (s *Snapshot) extractGeoInfo(rowID uint32) *GeoInfo {
	return cloneGeoInfo(s.getOrDecodeGeoInfo(rowID))
}

// resolveEntry 根据 row_id 解析 entryID 与 entry 字节偏移。
func (s *Snapshot) resolveEntry(rowID uint32) (entryID uint32, entryOff uint64, fc int, ok bool) {
	if rowID == 0 {
		return 0, 0, 0, false
	}
	geoID, asnID, usageID := s.readIPRow(rowID)
	gi := s.groupIndex
	// 优先级链与 Java/C# 对齐（API_CONTRACT §五.5）：双位置位的畸形文件
	// 按 asn > usage > geo 取维，不得走 switch default 静默选 geo。
	mask := s.groupDimMasks[gi] & 0x06
	if mask&0x02 != 0 {
		entryID = asnID
	} else if mask&0x04 != 0 {
		entryID = usageID
	} else {
		entryID = geoID
	}
	if entryID == 0 || entryID >= s.groupEntryCounts[gi] {
		return 0, 0, 0, false
	}
	fc = s.groupFieldCounts[gi]
	stride := s.groupStrides[gi]
	if stride <= 0 {
		return 0, 0, 0, false
	}
	strideU := uint64(stride)
	base := s.groupEntryOffsets[gi]
	dataLen := uint64(len(s.data))
	entryIDU := uint64(entryID)
	if base > dataLen || strideU > dataLen || entryIDU > math.MaxUint64/strideU {
		return 0, 0, 0, false
	}
	product := entryIDU * strideU
	if base > math.MaxUint64-product {
		return 0, 0, 0, false
	}
	entryOff = base + product
	if entryOff > dataLen-strideU {
		return 0, 0, 0, false
	}
	return entryID, entryOff, fc, true
}

// computeGeoInfoEntry 按 entryId + 预解析偏移直接解码全字段。
func (s *Snapshot) computeGeoInfoEntry(entryID uint32, entryOff uint64, fc int) *GeoInfo {
	// 把 per-group 切片提到循环外，避免每次字段读取都重复下标寻址 groupIndex。
	gi := s.groupIndex
	widths := s.groupFieldWidths[gi]
	offsets := s.groupFieldOffsets[gi]
	natives := s.groupFieldNative[gi]
	natTypes := s.groupFieldNativeType[gi]
	pools := s.groupPools[gi]
	values := make([]string, fc)
	for i := 0; i < fc; i++ {
		fo := entryOff + uint64(offsets[i])
		w := widths[i]
		if natives != nil && i < len(natives) && natives[i] {
			nt := 0
			if natTypes != nil && i < len(natTypes) {
				nt = natTypes[i]
			}
			values[i] = s.readNativeValue(fo, w, nt)
			continue
		}
		idx := s.readUintWidth(fo, w)
		if pools != nil && i < len(pools) && int(idx) < len(pools[i]) {
			values[i] = pools[i][idx]
			continue
		}
		values[i] = ""
	}
	return &GeoInfo{
		FieldNames: s.fieldNames,
		Values:     values,
		normMap:    s.normalizedMap,
		numeric:    s.numericFlags,
		pipe:       joinPipe(values),
		cacheKey:   entryID,
	}
}

// readNativeValue 原生标量字段解码：int 原样；float 按 6 位小数（NaN/Inf → ""，整数值 → 无小数点）。
func (s *Snapshot) readNativeValue(off uint64, w int, nt int) string {
	if w < 0 || off > uint64(len(s.data)) || uint64(w) > uint64(len(s.data))-off {
		return ""
	}
	if nt == 1 {
		if w == 4 {
			f := float64(math.Float32frombits(safeReadU32(s.data, off)))
			return formatFloat6(f)
		}
		f := math.Float64frombits(safeReadU64(s.data, off))
		return formatFloat6(f)
	}
	valNum := s.readUintWidth(off, w)
	return strconv.FormatUint(uint64(valNum), 10)
}

// formatFloat6 原生浮点格式化（FORMAT §10.5 统一契约）：整数值无小数点；
// 否则固定 6 位小数；NaN/Inf 返回 ""。
func formatFloat6(f float64) string {
	if math.IsNaN(f) || math.IsInf(f, 0) {
		return ""
	}
	if f == math.Trunc(f) {
		// int64 转换前必须范围保护（|v| < 2^63）：Go 规范规定超范围浮点→整数
		// 转换为实现相关行为。超范围整数走 'f',0 定点（无小数点、无科学计数法）。
		if f >= -9223372036854775808.0 && f < 9223372036854775808.0 {
			return strconv.FormatInt(int64(f), 10)
		}
		return strconv.FormatFloat(f, 'f', 0, 64)
	}
	return strconv.FormatFloat(f, 'f', 6, 64)
}

// ---------- 查询入口 ----------

func (r *QzdbReader) snapshot() *Snapshot {
	// 最终一致性：读者只要能 Load 到非 nil 指针，该快照就因本引用保持可达，
	// 其 finalizer（munmap）在读者放弃引用前不可能运行。
	// closedSnap 哨兵在此翻译为 nil：查询路径保持一次原子 Load、无锁。
	if s := r.snap.Load(); s != closedSnap {
		return s
	}
	return nil
}

// publishSnapshot 注册 finalizer 并以 CAS 发布快照：槽位为 closedSnap（已关闭）
// 时拒绝发布，Close/Reload 并发时不可复活；并发 Reload 间为后发布者胜。
// 返回 false 表示 s 从未对外可见，调用方可显式释放其 mmap（releaseUnpublished）。
func (r *QzdbReader) publishSnapshot(s *Snapshot) bool {
	if s != nil && s.release != nil {
		runtime.SetFinalizer(s, func(s *Snapshot) { s.release() })
	}
	for {
		cur := r.snap.Load()
		if cur == closedSnap {
			return false
		}
		if r.snap.CompareAndSwap(cur, s) {
			return true
		}
	}
}

// releaseUnpublished 释放一个从未成功发布的快照：取消 finalizer 后显式 munmap。
// 无人能持有其引用，直接释放安全；字节加载的快照 release 为 nil，无事可做。
func releaseUnpublished(s *Snapshot) {
	if s != nil && s.release != nil {
		runtime.SetFinalizer(s, nil)
		s.release()
	}
}

// Find 查询 IP 字符串；未命中或非法 IP 返回 (nil, nil)（契约 §4）。
func (r *QzdbReader) Find(ipStr string) (*GeoInfo, error) {
	s := r.snapshot()
	if s == nil {
		return nil, ErrClosed
	}
	if ipStr == "" {
		return nil, nil
	}
	res, ok := fastParseIp(ipStr)
	if !ok {
		return nil, nil
	}
	if res.isV4 {
		return r.findUint(s, res.v4)
	}
	return r.findV6(s, res.v6)
}

// FindUint 查询 IPv4 uint32。
func (r *QzdbReader) FindUint(ipInt uint32) (*GeoInfo, error) {
	s := r.snapshot()
	if s == nil {
		return nil, ErrClosed
	}
	return r.findUint(s, ipInt)
}

// FindV6Uint 查询 16 字节 IPv6 地址。
func (r *QzdbReader) FindV6Uint(ip16 [16]byte) (*GeoInfo, error) {
	s := r.snapshot()
	if s == nil {
		return nil, ErrClosed
	}
	return r.findV6(s, ip16)
}

// FindBytes 查询 16 字节地址（IPv4-mapped 自动降级）。
func (r *QzdbReader) FindBytes(ip16 [16]byte) (*GeoInfo, error) {
	s := r.snapshot()
	if s == nil {
		return nil, ErrClosed
	}
	if isV4Mapped(ip16) {
		return r.findUint(s, v4FromMapped(ip16))
	}
	return r.findV6(s, ip16)
}

// FindAddr 查询 netip.Addr（Go 原生 IP 类型重载，契约 §5.2）。
// IPv4-mapped IPv6 地址自动降级走 V4 Trie。
func (r *QzdbReader) FindAddr(addr netip.Addr) (*GeoInfo, error) {
	if !addr.IsValid() {
		return nil, nil
	}
	if addr.Is4() {
		a4 := addr.As4()
		return r.FindUint(uint32(a4[0])<<24 | uint32(a4[1])<<16 | uint32(a4[2])<<8 | uint32(a4[3]))
	}
	if addr.Is4In6() {
		a4 := addr.As4()
		return r.FindUint(uint32(a4[0])<<24 | uint32(a4[1])<<16 | uint32(a4[2])<<8 | uint32(a4[3]))
	}
	ip16 := addr.As16()
	return r.FindBytes(ip16)
}

func (r *QzdbReader) findUint(s *Snapshot, ip uint32) (*GeoInfo, error) {
	if !s.hasV4 {
		return nil, nil
	}
	rowID, err := s.trieWalkV4(ip)
	if err != nil {
		return nil, err
	}
	if rowID == 0 {
		return nil, nil
	}
	g := s.extractGeoInfo(rowID)
	if g == nil {
		return nil, nil
	}
	return g, nil
}

func (r *QzdbReader) findV6(s *Snapshot, ip [16]byte) (*GeoInfo, error) {
	if !s.hasV6 {
		return nil, nil
	}
	rowID, err := s.trieWalkV6(ip)
	if err != nil {
		return nil, err
	}
	if rowID == 0 {
		return nil, nil
	}
	g := s.extractGeoInfo(rowID)
	if g == nil {
		return nil, nil
	}
	return g, nil
}

func (s *Snapshot) extractGeoPipe(rowID uint32) string {
	if g := s.getOrDecodeGeoInfo(rowID); g != nil {
		return g.pipe
	}
	return ""
}

// FindStr 返回 toPipe() 字符串；未命中/非法返回 ""。
// 零拷贝快路径：缓存命中直接返回不可变字符串 g.pipe，避免 cloneGeoInfo 的 2 次堆分配。
func (r *QzdbReader) FindStr(ipStr string) string {
	s := r.snapshot()
	if s == nil || ipStr == "" {
		return ""
	}
	res, ok := fastParseIp(ipStr)
	if !ok {
		return ""
	}
	var rowID uint32
	var err error
	if res.isV4 {
		if !s.hasV4 {
			return ""
		}
		rowID, err = s.trieWalkV4(res.v4)
	} else {
		if !s.hasV6 {
			return ""
		}
		rowID, err = s.trieWalkV6(res.v6)
	}
	if err != nil || rowID == 0 {
		return ""
	}
	return s.extractGeoPipe(rowID)
}

// FindFields 字段投影查询：只解析 fields 指定的字段（对标 Java §9.6 投影模式）。
// fields 为空等价于 Find。只读取需要的字段，避免全字段解析的分配开销。
func (r *QzdbReader) FindFields(ipStr string, fields []string) (*GeoInfo, error) {
	if len(fields) == 0 {
		return r.Find(ipStr) // 语义等价 find，勿先 acquire 再二次 acquire
	}
	s := r.snapshot()
	if s == nil {
		return nil, ErrClosed
	}
	if ipStr == "" {
		return nil, nil
	}
	res, ok := fastParseIp(ipStr)
	if !ok {
		return nil, nil
	}
	var rowID uint32
	var err error
	if res.isV4 {
		rowID, err = s.trieWalkV4(res.v4)
	} else {
		rowID, err = s.trieWalkV6(res.v6)
	}
	if err != nil {
		return nil, err
	}
	if rowID == 0 {
		return nil, nil
	}
	return projectGeo(s.getOrDecodeGeoInfo(rowID), fields), nil
}

// ---------- 零分配查询 API（缓存命中 0 次堆分配） ----------

// findRowIDOn 在已取快照上解析 IP 并返回 rowId；空/非法 IP 返回 (0, nil)。
func findRowIDOn(s *Snapshot, ipStr string) (uint32, error) {
	if ipStr == "" {
		return 0, nil
	}
	res, ok := fastParseIp(ipStr)
	if !ok {
		return 0, nil
	}
	if res.isV4 {
		if !s.hasV4 {
			return 0, nil
		}
		return s.trieWalkV4(res.v4)
	}
	if !s.hasV6 {
		return 0, nil
	}
	return s.trieWalkV6(res.v6)
}

// FindView 返回快照解码缓存中的共享只读 *GeoInfo；缓存命中时零堆分配。
//
// 契约（§4/§9.6）：GeoInfo 的所有字段均为只读，可安全跨 goroutine 共享。
// 调用方绝不能修改返回值（尤其 Values 切片）；需要可变副本时用 Find / FindInto。
// 这是 FindBatch 的热路径实现，也是高并发只读查询的首选入口。
func (r *QzdbReader) FindView(ipStr string) (*GeoInfo, error) {
	s := r.snapshot()
	if s == nil {
		return nil, ErrClosed
	}
	rowID, err := findRowIDOn(s, ipStr)
	if err != nil || rowID == 0 {
		return nil, err
	}
	return s.getOrDecodeGeoInfo(rowID), nil
}

// FindViewUint 同 FindView，输入 IPv4 uint32。
func (r *QzdbReader) FindViewUint(ipInt uint32) (*GeoInfo, error) {
	s := r.snapshot()
	if s == nil {
		return nil, ErrClosed
	}
	if !s.hasV4 {
		return nil, nil
	}
	rowID, err := s.trieWalkV4(ipInt)
	if err != nil || rowID == 0 {
		return nil, err
	}
	return s.getOrDecodeGeoInfo(rowID), nil
}

// FindInto 把命中结果复制进调用方复用的 dst，命中返回 true。
//
// dst 可跨多次查询复用：Values 容量足够时完全不分配（首次或扩容除外），
// 因此适合「每次查询后立即消费」的热循环。dst 与内部缓存解耦，调用方可自由修改。
// dst 为 nil 时返回 false 且不报错（非法 IP 同样 false）。
func (r *QzdbReader) FindInto(ipStr string, dst *GeoInfo) (bool, error) {
	if dst == nil {
		return false, nil
	}
	g, err := r.FindView(ipStr)
	if err != nil || g == nil {
		return false, err
	}
	if cap(dst.Values) >= len(g.Values) {
		dst.Values = dst.Values[:len(g.Values)]
	} else {
		dst.Values = make([]string, len(g.Values))
	}
	copy(dst.Values, g.Values)
	dst.FieldNames = g.FieldNames // 只读共享元数据
	dst.normMap = g.normMap
	dst.numeric = g.numeric
	dst.pipe = g.pipe // 缓存已预编码的 to_pipe 文本
	dst.cacheKey = g.cacheKey
	return true, nil
}

// FieldIndex 返回字段名的文件内下标（归一化匹配）；未知字段返回 -1。
// 零分配：已归一化名字走哈希表，带 '_'/'-' 的名字退化为 O(字段数) 扫描，
// 仅用于 FieldIndex/FindField 的一次性预解析，不进入每次查询的热路径。
func (r *QzdbReader) FieldIndex(name string) int {
	s := r.snapshot()
	if s == nil || name == "" {
		return -1
	}
	return s.fieldIndex(name)
}

func (s *Snapshot) fieldIndex(name string) int {
	if name == "" {
		return -1
	}
	// 快路径：名字本身已归一化（全小写、无 _/-）时直接哈希查找，零分配。
	normalized := true
	for i := 0; i < len(name); i++ {
		c := name[i]
		if c == '_' || c == '-' || (c >= 'A' && c <= 'Z') {
			normalized = false
			break
		}
	}
	if normalized {
		if idx, ok := s.normalizedMap[name]; ok {
			return idx
		}
		return -1
	}
	// 慢路径：逐字段零分配归一化比较（字段数通常 <= 25）。
	for i, fn := range s.fieldNames {
		if normalizedEqual(name, fn) {
			return i
		}
	}
	return -1
}

// normalizedEqual 零分配比较：key 与 target 都按归一化规则（小写、去 '_'/'-'）
// 比较，等价于 normalizeKey(key) == normalizeKey(target)，但不产生字符串分配。
func normalizedEqual(key, target string) bool {
	j := 0
	for i := 0; i < len(key); i++ {
		c := key[i]
		if c == '_' || c == '-' {
			continue
		}
		if c >= 'A' && c <= 'Z' {
			c += 'a' - 'A'
		}
		for j < len(target) && (target[j] == '_' || target[j] == '-') {
			j++
		}
		if j >= len(target) {
			return false
		}
		t := target[j]
		if t >= 'A' && t <= 'Z' {
			t += 'a' - 'A'
		}
		if c != t {
			return false
		}
		j++
	}
	for j < len(target) && (target[j] == '_' || target[j] == '-') {
		j++
	}
	return j == len(target)
}

// FindField 只返回一个字段的字符串（缓存/池内字符串，零拷贝）。
// 未命中、非法 IP 或未知字段返回 ("", nil)；只有 reader 已关闭或库损坏才返回 error。
// 字段名归一化规则与 Get/HasField 一致。
func (r *QzdbReader) FindField(ipStr, field string) (string, error) {
	s := r.snapshot()
	if s == nil {
		return "", ErrClosed
	}
	idx := s.fieldIndex(field)
	if idx < 0 {
		return "", nil
	}
	return r.findFieldIndexOn(s, ipStr, idx)
}

// FindFieldIndex 按预解析下标直接返回字段值，跳过完整 GeoInfo 构造。
// 典型用法：启动时用 FieldIndex 预解析 country_code/asn/usage_type 等下标，
// 线上热路径只调用 FindFieldIndex，缓存命中时 0 次堆分配。
func (r *QzdbReader) FindFieldIndex(ipStr string, fieldIndex int) (string, error) {
	s := r.snapshot()
	if s == nil {
		return "", ErrClosed
	}
	if fieldIndex < 0 {
		return "", nil
	}
	return r.findFieldIndexOn(s, ipStr, fieldIndex)
}

func (r *QzdbReader) findFieldIndexOn(s *Snapshot, ipStr string, fieldIndex int) (string, error) {
	rowID, err := findRowIDOn(s, ipStr)
	if err != nil || rowID == 0 {
		return "", err
	}
	if v, ok := s.readFieldValue(rowID, fieldIndex); ok {
		return v, nil
	}
	return "", nil
}

// readFieldValue 直接从 GeoEntry 读取单字段，不构造 GeoInfo、不触碰解码缓存。
// 字符串池字段返回池内不可变 string（零拷贝）；原生标量字段按契约格式化。
func (s *Snapshot) readFieldValue(rowID uint32, fieldIndex int) (string, bool) {
	entryID, entryOff, fc, ok := s.resolveEntry(rowID)
	if !ok || entryID == 0 || fieldIndex < 0 || fieldIndex >= fc {
		return "", false
	}
	gi := s.groupIndex
	widths := s.groupFieldWidths[gi]
	offsets := s.groupFieldOffsets[gi]
	natives := s.groupFieldNative[gi]
	natTypes := s.groupFieldNativeType[gi]
	pools := s.groupPools[gi]
	if fieldIndex >= len(widths) || fieldIndex >= len(offsets) {
		return "", false
	}
	fo := entryOff + uint64(offsets[fieldIndex])
	w := widths[fieldIndex]
	if natives != nil && fieldIndex < len(natives) && natives[fieldIndex] {
		nt := 0
		if natTypes != nil && fieldIndex < len(natTypes) {
			nt = natTypes[fieldIndex]
		}
		return s.readNativeValue(fo, w, nt), true
	}
	idx := s.readUintWidth(fo, w)
	if pools != nil && fieldIndex < len(pools) && int(idx) < len(pools[fieldIndex]) {
		return pools[fieldIndex][idx], true
	}
	return "", true
}

// ---------- 低级行号 ----------

// LookupRowId 返回 row_id（0 表示未命中/非法）。
func (r *QzdbReader) LookupRowId(ipStr string) uint32 {
	s := r.snapshot()
	if s == nil {
		return 0
	}
	if ipStr == "" {
		return 0
	}
	res, ok := fastParseIp(ipStr)
	if !ok {
		return 0
	}
	if res.isV4 {
		rowID, _ := s.trieWalkV4(res.v4)
		return rowID
	}
	rowID, _ := s.trieWalkV6(res.v6)
	return rowID
}

// LookupRowIdUint 返回 IPv4 uint32 的 row_id。
func (r *QzdbReader) LookupRowIdUint(ipInt uint32) uint32 {
	s := r.snapshot()
	if s == nil || !s.hasV4 {
		return 0
	}
	rowID, _ := s.trieWalkV4(ipInt)
	return rowID
}

// LookupRowIdV6 返回 16 字节 IPv6 的 row_id。
func (r *QzdbReader) LookupRowIdV6(ip16 [16]byte) uint32 {
	s := r.snapshot()
	if s == nil || !s.hasV6 {
		return 0
	}
	rowID, _ := s.trieWalkV6(ip16)
	return rowID
}

// LookupRowIdBytes 返回 4/16 字节地址的 row_id（长度非法返回 0）。
// 16 字节的 IPv4-mapped 地址（::ffff:a.b.c.d）自动降级为 V4 查询，与 FindBytes 语义一致。
func (r *QzdbReader) LookupRowIdBytes(ip []byte) uint32 {
	if len(ip) == 16 {
		var v6 [16]byte
		copy(v6[:], ip)
		if isV4Mapped(v6) {
			return r.LookupRowIdUint(v4FromMapped(v6))
		}
		return r.LookupRowIdV6(v6)
	}
	if len(ip) == 4 {
		return r.LookupRowIdUint(uint32(ip[0])<<24 | uint32(ip[1])<<16 | uint32(ip[2])<<8 | uint32(ip[3]))
	}
	return 0
}

// RowIds 是 row_id 三元组（geoId, asnId, usageId）。
type RowIds struct {
	GeoID   uint32
	AsnID   uint32
	UsageID uint32
}

// LookupIds 返回 row_id 对应各维度 ID；越界返回 nil。
func (r *QzdbReader) LookupIds(rowID uint32) *RowIds {
	s := r.snapshot()
	if s == nil || rowID == 0 || uint64(rowID) >= s.rowCount {
		return nil
	}
	geoID, asnID, usageID := s.readIPRow(rowID)
	return &RowIds{GeoID: geoID, AsnID: asnID, UsageID: usageID}
}

// ---------- 元信息自省 ----------

// GetVersion 返回 Metadata 版本；无则返回 ""。
func (r *QzdbReader) GetVersion() string {
	if s := r.snapshot(); s != nil {
		return s.version
	}
	return ""
}

// Version 是 GetVersion 的别名（兼容旧 API）。
func (r *QzdbReader) Version() string { return r.GetVersion() }

// GetDataMonth 返回数据期号 "yyyy-MM"。
func (r *QzdbReader) GetDataMonth() string {
	if s := r.snapshot(); s != nil {
		return s.dataMonth
	}
	return ""
}

// GetEdition 返回版本档次（std/pro/asn/max/ult）。
func (r *QzdbReader) GetEdition() string {
	if s := r.snapshot(); s != nil {
		return s.edition
	}
	return ""
}

// GetVersionMask 返回 Header.VersionMask（偏移 6）原值：one-hot 版本位掩码。
// bit0=std, bit1=asn, bit2=pro, bit3=max, bit4=ult（FORMAT §3.1）。
func (r *QzdbReader) GetVersionMask() uint16 {
	if s := r.snapshot(); s != nil {
		return s.versionMask
	}
	return 0
}

// GetEditionSource 报告 GetEdition 命中了哪条规则：
// version_mask | metadata | inferred | unknown。
func (r *QzdbReader) GetEditionSource() string {
	if s := r.snapshot(); s != nil {
		return s.editionSource
	}
	return EditionSourceUnknown
}

// GetFieldNamesSource 报告 GetFieldNames 的来源：metadata | edition | synthetic。
//
// metadata 表示字段名是从文件里读出来的；edition 表示文件没写、由 SDK 按其声明的
// 档次补上规范表；synthetic 表示两者都没有，名字只是位置占位符，按名取值无意义。
func (r *QzdbReader) GetFieldNamesSource() string {
	if s := r.snapshot(); s != nil {
		return s.fieldNamesSource
	}
	return FieldNamesSourceSynthetic
}

// GetScope 返回数据覆盖范围（FORMAT §8.2 Metadata TLV type=6，v2.4 权威来源；
// 文件无该条目时返回 ""）。
func (r *QzdbReader) GetScope() string {
	if s := r.snapshot(); s != nil {
		return s.scope
	}
	return ""
}

// GetBuildTime 返回构建日期 "yyyy-MM-dd"。
func (r *QzdbReader) GetBuildTime() string {
	if s := r.snapshot(); s != nil {
		return s.buildTimeStr
	}
	return ""
}

// GetDescription 返回 Metadata 描述；无则返回 ""。
func (r *QzdbReader) GetDescription() string {
	if s := r.snapshot(); s != nil {
		return s.description
	}
	return ""
}

// GetFileHash 返回文件 CRC32 十六进制字符串（8 位小写）。
func (r *QzdbReader) GetFileHash() string {
	if s := r.snapshot(); s != nil {
		return s.fileHashHex()
	}
	return ""
}

// GetFieldNames 返回当前版本组字段名。
func (r *QzdbReader) GetFieldNames() []string {
	if s := r.snapshot(); s != nil {
		return slices.Clone(s.fieldNames)
	}
	return nil
}

// FieldNames 是 GetFieldNames 的别名（兼容旧 API）。
func (r *QzdbReader) FieldNames() []string { return r.GetFieldNames() }

// HasField 判断当前版本组是否包含指定字段（大小写/下划线不敏感）。
func (r *QzdbReader) HasField(name string) bool {
	s := r.snapshot()
	if s == nil {
		return false
	}
	_, ok := s.normalizedMap[normalizeKey(name)]
	return ok
}

// VerifyCRC 重新计算全文件 CRC32 并与存储值比对。
func (r *QzdbReader) VerifyCRC() bool {
	s := r.snapshot()
	if s == nil {
		return false
	}
	return s.verifyCrcNow()
}

// GetGroupCount 返回版本组数量。
func (r *QzdbReader) GetGroupCount() int {
	if s := r.snapshot(); s != nil {
		return s.actualGroups
	}
	return 0
}

// GetPoolCount 返回 Header poolCount。
func (r *QzdbReader) GetPoolCount() int {
	if s := r.snapshot(); s != nil {
		return s.poolCount
	}
	return 0
}

// PoolCount 是 GetPoolCount 的别名（兼容旧 API）。
func (r *QzdbReader) PoolCount() int { return r.GetPoolCount() }

// GetGroupIndex 返回当前版本组索引。
func (r *QzdbReader) GetGroupIndex() int {
	if s := r.snapshot(); s != nil {
		return s.groupIndex
	}
	return 0
}

// ---------- 加载 / 热更新 / 释放 ----------

// Open 便捷构造器：从文件路径打开一个 QzdbReader。verifyCrc=true 时强制校验。
// 需要更多选项时用 NewBuilder。
func Open(dbPath string, groupIndex int, verifyCrc bool) (*QzdbReader, error) {
	return NewBuilder(dbPath).GroupIndex(groupIndex).VerifyCRC(verifyCrc).Build()
}

// OpenBufferNoCopy 零拷贝变体：以内存字节加载 QzdbReader，不拷贝传入的 data。
// 调用方必须保证 data 在 QzdbReader 生命周期内只读且不被释放，否则行为未定义。
// 适用于 embed.FS / mmap 等常驻只读数据场景，避免大文件一次性内存翻倍。
func OpenBufferNoCopy(data []byte, groupIndex int, verifyCrc bool) (*QzdbReader, error) {
	return NewBuilderBytesNoCopy(data).GroupIndex(groupIndex).VerifyCRC(verifyCrc).Build()
}

// reloadPublishGate 测试专用：在 Reload/ReloadBuffer 发布前注入屏障，确定性制造
// 「Reload 构建 → Close → 发布」交错；生产恒为 nil，零开销。
var reloadPublishGate func()

// Close 卸载当前快照（幂等；关闭后查询安全失败）。槽位改为 closedSnap 哨兵，
// 此后 publishSnapshot 的 CAS 必然失败——关闭态不可逆。mmap 的实际释放由
// GC finalizer 在最后一个引用消失后执行。
func (r *QzdbReader) Close() error {
	r.snap.Swap(closedSnap)
	return nil
}

// Reload 原子热替换数据文件（强制 CRC，失败保留旧快照；已关闭则拒绝发布）。
func (r *QzdbReader) Reload(path string) error {
	cur := r.snapshot()
	if cur == nil {
		return newErr(ErrCodeInvalidParam, "reader is closed")
	}
	ns, err := buildSnapshotFromFile(path, cur.groupIndex, true)
	if err != nil {
		return err // 旧快照仍在位，继续服务
	}
	ns.Warmup()
	if reloadPublishGate != nil {
		reloadPublishGate()
	}
	if !r.publishSnapshot(ns) {
		releaseUnpublished(ns) // Close 后不可复活：从未发布的映射显式归还，不等 GC
		return newErr(ErrCodeInvalidParam, "reader is closed")
	}
	return nil
}

// ReloadBuffer 原子热替换内存字节（强制 CRC，失败保留旧快照；已关闭则拒绝发布）。
func (r *QzdbReader) ReloadBuffer(b []byte) error {
	cur := r.snapshot()
	if cur == nil {
		return newErr(ErrCodeInvalidParam, "reader is closed")
	}
	ns, err := buildSnapshotFromBytes(b, cur.groupIndex, true)
	if err != nil {
		return err // 旧快照仍在位，继续服务
	}
	ns.Warmup()
	if reloadPublishGate != nil {
		reloadPublishGate()
	}
	if !r.publishSnapshot(ns) {
		releaseUnpublished(ns)
		return newErr(ErrCodeInvalidParam, "reader is closed")
	}
	return nil
}

// Warmup 主动触碰跳表与节点内存页（按 4096 字节步长），消除冷页在首查时的抖动。
func (r *QzdbReader) Warmup() {
	if s := r.snapshot(); s != nil {
		s.Warmup()
	}
}

// ---------- 文件 / 字节加载 ----------

func checkedMmapSize(size int64) (int, error) {
	if size < 0 || uint64(size) > uint64(^uint(0)>>1) {
		return 0, newErr(ErrCodeInvalidParam, "database file length is not representable for mmap")
	}
	return int(size), nil
}

func buildSnapshotFromFile(path string, groupIndex int, verifyCrc bool) (*Snapshot, error) {
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	fi, err := f.Stat()
	if err != nil {
		return nil, err
	}
	if fi.Size() < 192 {
		return nil, newErr(ErrCodeBadHeader, "file too small for QZDB header")
	}
	size, err := checkedMmapSize(fi.Size())
	if err != nil {
		return nil, err
	}
	data, release, err := mmapFile(f, size)
	if err != nil {
		return nil, err
	}
	snap, err := buildSnapshot(data, release, groupIndex, verifyCrc)
	if err != nil {
		// buildSnapshot 的 release 闭包只在快照成功安装后才会被调用；
		// 解析失败（BadMagic/CRC/越界）时必须在这里归还映射，否则打开失败即泄漏。
		release()
		return nil, err
	}
	return snap, nil
}

func buildSnapshotFromBytes(b []byte, groupIndex int, verifyCrc bool) (*Snapshot, error) {
	if len(b) < 192 {
		return nil, newErr(ErrCodeBadHeader, "buffer too small for QZDB header")
	}
	cp := make([]byte, len(b))
	copy(cp, b)
	return buildSnapshot(cp, nil, groupIndex, verifyCrc)
}
