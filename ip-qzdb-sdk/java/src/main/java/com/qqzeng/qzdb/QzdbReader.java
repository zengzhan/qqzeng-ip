package com.qqzeng.qzdb;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.net.InetAddress;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Optional;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicIntegerArray;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.atomic.AtomicReferenceArray;
import java.util.stream.Stream;
import java.util.zip.CRC32;

/**
 * QZDB 高性能 IP 数据库查询引擎 (QzdbReader)
 * <p>
 * 采用无锁 (Lock-Free) 内存视图与原子替换 (Volatile Snapshot) 架构，支持文件 Mmap 与内存 Buffer 两种加载模式。
 * <p>
 * 格式依据 docs/QZDB_FORMAT.md（192 字节 Header、Jump Table + Patricia Trie、IPRow 间接层、
 * GroupMetadataTable/GROUP_SCHEMA 动态布局、原生标量字段、String Pools、Metadata TLV、CRC32）。
 * API 依据 docs/QZDB_SDK_API.md v2.4。
 */
public final class QzdbReader implements AutoCloseable {

    private static final int HEADER_SIZE = 192;
    private static final int SENTINEL = 0x80000000;
    private static final int SENTINEL_MASK_24 = 0x7FFFFF;
    private static final int SENTINEL_MASK_31 = 0x7FFFFFFF;
    /** poolIdxSize ≤ 3 → 池索引最大 2^24-1，count 超出即视为损坏（防 OOM 护栏）。 */
    private static final int MAX_POOL_COUNT = 1 << 24;
    private static final byte[] ZERO4 = new byte[4];
    /**
     * 每个十六进制字符的数值查表；非十六进制字符为 -1。
     * <p>
     * <b>刻意保留这张表，不换 {@code java.util.HexFormat}：</b>IPv6 解析热路径每个
     * 十六进制位都要查一次，{@code HexFormat} 是字符级 API（{@code isHexDigit} /
     * {@code parseHex}），拿不到"char → value"这一步的一次数组读。
     * {@code parseHex} 还要建 String，是净损失。JDK 27 评估 §6 P2 建议换掉的
     * 是 {@code fileHashHex()} 那类冷路径的手写表，不包括本表。
     */
    private static final int[] HEX_DIGITS = new int[128];
    private static final ThreadLocal<java.text.DecimalFormat> FLOAT6 =
            ThreadLocal.withInitial(() -> new java.text.DecimalFormat("0.000000",
                    java.text.DecimalFormatSymbols.getInstance(Locale.US)));
    /**
     * IPv6 解析用的每线程 16 字节暂存缓冲。
     * <p>
     * 语义：<b>仅在单次调用内使用，绝不逃逸出调用栈</b>（不写入缓存、不返回给调用方、
     * 不跨调用持有），因此复用是安全的；{@link #parseIPv6Into} 入口整体清零，
     * 复用残留不会泄漏到结果里。
     * <p>
     * 代价：每线程 16 字节 + 一个 ThreadLocal 条目，线程池化场景下可忽略。
     * 收益：IPv6 查询路径 404 B/op → 0 B/op。
     */
    private static final ThreadLocal<byte[]> V6_SCRATCH = ThreadLocal.withInitial(() -> new byte[16]);

    /** FORMAT §10.5 统一契约：整数值无小数点、非整数固定 6 位小数、NaN/Inf 为 ""。 */
    static String formatNativeFloat(float v) {
        if (Float.isNaN(v) || Float.isInfinite(v)) return "";
        return formatNativeFloat((double) v);   // float→double 拓宽无损，语义等价
    }

    static String formatNativeFloat(double v) {
        if (Double.isNaN(v) || Double.isInfinite(v)) return "";
        if (v == Math.floor(v)) {
            // cast 到 long 前范围保护（|v| < 2^63）：Java 超范围转换饱和到
            // Long.MAX/MIN，结果错误。超范围整数走精确定点展开。
            // 注意：不能用 String.format("%.0f") —— 它按最短 round-trip
            // 数字补零而非精确二进制展开（2^63 → "9223372036854776000"、
            // 1e300 尾数失真），违反 §10.5；BigDecimal(double) 构造器精确。
            if (v >= -9223372036854775808.0 && v < 9223372036854775808.0)
                return Long.toString((long) v);
            return new java.math.BigDecimal(v).toPlainString();
        }
        return FLOAT6.get().format(v);
    }

    static {
        java.util.Arrays.fill(HEX_DIGITS, -1);
        for (int i = 0; i < 10; i++) HEX_DIGITS['0' + i] = i;
        for (int i = 0; i < 6; i++) {
            HEX_DIGITS['a' + i] = 10 + i;
            HEX_DIGITS['A' + i] = 10 + i;
        }
    }

    // ------------------------------------------------------------------
    // 版本档次注册表（FORMAT §3.1 / §10.3）
    //
    // 文件是自描述的：Header.VersionMask（偏移 6）与每个 GROUP_SCHEMA.groupId
    // 都携带 one-hot 档次位掩码。这个位掩码——而不是字段数——才是权威的档次信号。
    // EDITION_BY_BIT 是规范的「位 -> 名字」注册表；将来新增档次只需在这里追加一位、
    // 在 EDITION_FIELD_NAMES 追加一行，任何解析代码都不用改。
    // ------------------------------------------------------------------
    static final String[] EDITION_BY_BIT = {"std", "asn", "pro", "max", "ult"}; // bit0..bit4

    /** 各档次的规范字段顺序（FORMAT 附录一）。仅在文件没带 Metadata field_names 时使用，绝不覆盖文件自己的名字。 */
    static final Map<String, String[]> EDITION_FIELD_NAMES = Map.of(
            "std", new String[]{"continent", "country_code", "country", "province", "city", "isp"},
            "asn", new String[]{"continent", "country_code", "country", "isp", "asn", "as_name",
                    "as_domain", "usage_type"},
            "pro", new String[]{"continent", "country_code", "country", "province", "city", "district",
                    "geo_id", "longitude", "latitude", "timezone", "isp"},
            "max", new String[]{"continent", "country_code", "country", "province", "city", "district",
                    "geo_id", "longitude", "latitude", "timezone", "isp", "asn", "as_name",
                    "as_domain", "usage_type"},
            "ult", new String[]{"continent", "continent_en", "country_code", "country_alpha3", "country",
                    "country_en", "province", "province_en", "city", "city_en", "district",
                    "district_en", "geo_id", "longitude", "latitude", "timezone", "languages",
                    "currency_code", "phone_prefix", "emoji_flag", "isp", "asn", "as_name",
                    "as_domain", "usage_type"});

    // 来源标记。8 种 SDK 里字符串值完全一致，跨语言校验可直接比对。
    /** 来自 VersionMask / groupId（权威）。 */
    public static final String EDITION_SOURCE_VERSION_MASK = "version_mask";
    /** 来自 Metadata primary_version / version_list。 */
    public static final String EDITION_SOURCE_METADATA = "metadata";
    /** 兜底：字段数唯一匹配。 */
    public static final String EDITION_SOURCE_INFERRED = "inferred";
    /** 确实判定不出来。 */
    public static final String EDITION_SOURCE_UNKNOWN = "unknown";

    /** 字段名来自文件自己的 Metadata。 */
    public static final String FIELD_NAMES_SOURCE_METADATA = "metadata";
    /** 字段名来自已知档次的规范表。 */
    public static final String FIELD_NAMES_SOURCE_EDITION = "edition";
    /** 字段名是 field_0..field_N-1 占位符。 */
    public static final String FIELD_NAMES_SOURCE_SYNTHETIC = "synthetic";

    /** 反向索引：字段数 -> 档次，只在该字段数唯一对应一个档次时才建立。 */
    private static final Map<Integer, String> EDITION_BY_FIELD_COUNT = buildEditionByFieldCount();

    private static Map<Integer, String> buildEditionByFieldCount() {
        Map<Integer, String> m = new HashMap<>();
        for (Map.Entry<String, String[]> e : EDITION_FIELD_NAMES.entrySet()) {
            int n = e.getValue().length;
            m.put(n, m.containsKey(n) ? null : e.getKey()); // 基数撞车 -> null（不唯一即弃用）
        }
        return m;
    }

    /** 把 one-hot 档次位掩码解析成档次名；不是 one-hot 就返回 ""。 */
    static String editionFromMask(int mask) {
        if (mask <= 0 || (mask & (mask - 1)) != 0) return ""; // 0 或多于一位 -> 不是单一档次
        int bit = Integer.numberOfTrailingZeros(mask);
        return bit < EDITION_BY_BIT.length ? EDITION_BY_BIT[bit] : "";
    }

    /**
     * 不可变只读数据快照（构造完成后经 AtomicReference 安全发布，此后只读）。
     */
    private static final class Snapshot {
        ByteBuffer data;
        int dataLen;
        /**
         * mmap 数据源（堆内 ByteBuffer 加载时为 null）。释放必须通过它，不能靠
         * {@code data instanceof MappedByteBuffer} 判断：实测 Arena 视图的具体类型是
         * {@code DirectByteBufferR}，而它**是** MappedByteBuffer 的子类，instanceof 反而
         * 会为 true——靠类型判断既会误伤（对非 mmap 的 direct buffer 调 Unsafe）也依赖
         * JDK 内部实现。用 source 是否为 null 表达“是否存在需要释放的映射”才是准确语义。
         */
        MmapSource source;
        /**
         * 构造期固化的映射标志：绝不可用会被 {@link #unmapIfMapped()} 置空的 {@code source}
         * 判定是否映射快照，否则已退役快照被置空后会被 {@link #tryPin()} 误判为堆内快照，
         * 进而放行并发读者去读已 munmap 的内存（JDK 17-21 SIGSEGV / JDK 25+ 异常）。
         */
        final boolean mapped;
        /**
         * 分条引用计数 + 延迟判零标志：彻底消除 16+ 线程共享单例时的单核 CAS 写争用。
         * <p>
         * 安全性：每个线程通过不可变的 {@code Thread.hashCode()} 固定映射到同一条槽位，
         * 同线程的 {@link #tryPin()} 与 {@link #releasePin()} 必命中同一 {@code AtomicIntegerArray} 元素，
         * 因此每条槽位严格线性化（规避了 {@code LongAdder} 跨槽增量/减量导致的 {@code sum()} 瞬时归零竞态）。
         * <p>
         * 正常热路径 {@link #unmapPending} 为 {@code false}，{@link #releasePin()} 仅做一次无争用原子自减；
         * 仅在快照被 {@link #retire()} 标记退休后才检查全槽位是否归零并由最后一个退出的线程执行 {@link #unmapIfMapped()}。
         */
        private static final int PIN_STRIPE_COUNT = 64;
        private static final int PIN_STRIPE_MASK = PIN_STRIPE_COUNT - 1;
        private static final int PIN_STRIPE_STRIDE = 32; // 32 ints = 128B/stripe，避免 64B/128B 缓存行伪共享
        private final AtomicIntegerArray pinStripes;
        private volatile boolean unmapPending;
        private final AtomicBoolean unmapped = new AtomicBoolean(false);

        private static int pinStripeSlot() {
            int h = Thread.currentThread().hashCode();
            return ((h ^ (h >>> 16)) & PIN_STRIPE_MASK) * PIN_STRIPE_STRIDE;
        }

        boolean tryPin() {
            if (!mapped) return true;
            if (unmapPending) return false;
            int slot = pinStripeSlot();
            pinStripes.getAndIncrement(slot);
            if (unmapPending) {
                pinStripes.getAndDecrement(slot);
                tryUnmapIfQuiescent();
                return false;
            }
            return true;
        }

        void releasePin() {
            if (!mapped) return;
            pinStripes.getAndDecrement(pinStripeSlot());
            if (unmapPending) {
                tryUnmapIfQuiescent();
            }
        }

        void retire() {
            if (!mapped) return;
            unmapPending = true;
            tryUnmapIfQuiescent();
        }

        private void tryUnmapIfQuiescent() {
            if (unmapped.get()) return;
            for (int i = 0; i < PIN_STRIPE_COUNT; i++) {
                if (pinStripes.get(i * PIN_STRIPE_STRIDE) != 0) {
                    return;
                }
            }
            if (unmapped.compareAndSet(false, true)) {
                unmapIfMapped();
            }
        }

        /**
         * final：下面的 geoCache 以 entryId 单独作键，其正确性完全依赖
         * 「groupIndex 在单个 Snapshot 生命周期内不变」这一不变量。切换分组走的
         * 是重建 Snapshot 的路径（见 Builder 与 reload），绝不能就地改这个字段，
         * 否则缓存会跨组返回错误数据。加 final 让编译器替我们守住它。
         */
        final int groupIndex;

        // Header 元数据
        int flags;
        boolean hasV4;
        boolean hasV6;
        boolean v4Node24;
        boolean v6Node24;
        int v6JumpBits;
        int poolCount;
        int poolIdxSize;
        int rowCount;
        int v4NodeCount;
        int v6NodeCount;
        int ipRowSize;
        int buildDate;          // yyyyMMdd（Header 偏移 32）

        // 偏移量
        long offRowSchema;
        long offGroupSchema;
        long offV4Jump;
        long offV4Nodes;
        long offV6Jump;
        long offV6Nodes;
        long offIPRow;
        long offGeoEntries;
        long offPools;
        long offMeta;

        // IPRow 动态宽度与偏移（ROW_SCHEMA 驱动，默认 3/3/0, 0/3/6）
        int rowGeoWidth;
        int rowAsnWidth;
        int rowUsageWidth;
        int rowGeoOffset;
        int rowAsnOffset;
        int rowUsageOffset;

        // 版本组布局（GroupMetadataTable + GROUP_SCHEMA + 兜底）
        int actualGroups;
        int[] groupFieldCounts;
        long[] groupEntryCounts;
        int[] groupDimMasks;
        long[] groupEntryOffsets;
        int[] groupStrides;
        int[][] groupFieldWidths;
        int[][] groupFieldOffsets;
        boolean[][] groupFieldNative;
        int[][] groupFieldNativeType;
        /** 每组的 one-hot 档次位掩码（GROUP_SCHEMA.groupId；0 = 未声明）。 */
        int[] groupIds;
        /** 逐组解析出的字段名。dimensionMask 修复与跨组查询都要用到非当前组的名字。 */
        String[][] groupFieldNames;

        String[][][] pools;

        // 字段名与归一化索引（加载期一次性构建，见 SDK 规范 §6.1 性能强制项）
        String[] fieldNames;
        Map<String, Integer> normalizedFieldMap;
        /** 原名 → 索引，快照级共享：GeoInfo.get() 的规范名精确命中路径，避免每实例建表。 */
        Map<String, Integer> exactFieldMap;
        boolean[] numericFieldFlags;

        // 元数据属性
        String version;      // Metadata type=1 version_list（无则 ""）
        String description;  // Metadata type=3 description（无则 ""）
        String dataMonth;    // Metadata type=5 data_month（权威）-> "yyyy-MM"，回落 Header BuildDate（无则 ""）
        String buildTimeStr; // Header BuildDate -> "yyyy-MM-dd"（无则 ""）
        String edition;      // 按 §10.3 优先级判定：groupId/VersionMask -> Metadata -> 字段数 -> ""
        String editionSource;    // edition 命中了哪条规则
        String fieldNamesSource; // fieldNames 是读出来的还是补出来的
        int versionMask;         // Header 偏移 6：文件级 one-hot 档次位掩码
        String scope;        // Metadata type=6 scope（v2.4 权威；无条目则 ""，§13.1）

        // CRC32（canonical：CRC 字段填 0 计算）。open 校验时顺带得出，否则首次 getFileHash 惰性计算。
        long storedCrc;
        volatile Long canonicalCrc;
        private int geoEntryGroupCount;

        /**
         * Per-snapshot 有界、无锁 GeoInfo 解码缓存，direct-indexed by entryId
         * （groupIndex 在单个 Snapshot 内固定，无需入 key）。命中同一 slot 的不同
         * entryId 视为碰撞，直接淘汰重算（解码是确定性、无副作用的，重算代价可接受）。
         * <p>
         * 用 {@link AtomicReferenceArray} 发布不可变的 {@link CacheEntry}：单个
         * volatile 写发布 (key, value) 整体，读者要么看到旧条目、要么看到完整
         * 的新条目，不会读到"key 已更新但 value 还没写"的撕裂状态——不需要锁。
         * 这一处补齐的正是 QZDB C/Go/Rust/C#/Node/PHP/Python 七种 SDK 都有、
         * 唯独 Java 缺失的解码缓存。
         */
        // 64K 直接映射槽（≈512KB/快照）：max/ult 全球库 entry 达 1e5 量级，
        // 16K 槽随机流下碰撞淘汰频繁；扩到 64K 后 miss 解码（25 字段解包 +
        // 数组分配）显著减少，内存代价仍远小于 Go 的 256K 槽。
        private static final int GEO_CACHE_CAP = 1 << 16;
        private final AtomicReferenceArray<CacheEntry> geoCache = new AtomicReferenceArray<>(GEO_CACHE_CAP);

        /**
         * 解码缓存条目。两个字段全 final、语义不可变 → 用 record 表达，
         * 少一层手写构造器，且 {@code equals} 天然按值语义（原本也没有覆盖 equals，
         * 这里刻意<b>不</b>需要它：缓存只做身份比较与内容读取，不参与查找）。
         */
        private record CacheEntry(int entryId, GeoInfo value) {
        }

        Snapshot(ByteBuffer buffer, int groupIndex, boolean verifyCrc, MmapSource source) throws QzdbException {
            this.data = buffer.duplicate().order(ByteOrder.LITTLE_ENDIAN);
            this.dataLen = data.capacity();
            this.groupIndex = groupIndex;
            this.source = source;
            this.mapped = (source != null);
            this.pinStripes = this.mapped ? new AtomicIntegerArray(PIN_STRIPE_COUNT * PIN_STRIPE_STRIDE) : null;

            parseHeader();
            parseSectionBounds();
            parseRowSchema();
            parseGroups();
            parseMetadata();

            if (verifyCrc) {
                long calc = computeCanonicalCrc(data);
                this.canonicalCrc = calc;
                if (calc != storedCrc) {
                    throw new QzdbException(ErrorCode.CORRUPTED,
                            String.format("CRC32 checksum mismatch: stored=0x%08x calculated=0x%08x — database corrupted or truncated",
                                    storedCrc, calc));
                }
            }

            this.pools = parsePools();
        }

        /**
         * 主动触碰跳表与节点内存页（按 4096 字节步长），消除冷页在首查时的抖动。
         * 在 Reload 中于 atomic swap 前调用，确保新快照的页面已预热入 OS Page Cache。
         */
        void warmup() {
            warmupSnapshot(this, false);
        }

        private void parseHeader() throws QzdbException {
            if (dataLen < HEADER_SIZE) {
                throw new QzdbException(ErrorCode.CORRUPTED, "File too small for QZDB header: " + dataLen + " bytes");
            }
            if (data.get(0) != 'Q' || data.get(1) != 'Z' || data.get(2) != 'D' || data.get(3) != 'B') {
                throw new QzdbException(ErrorCode.BAD_MAGIC, "Invalid magic, expected QZDB");
            }
            int fmtVer = data.get(4) & 0xFF;
            if (fmtVer != 1) {
                throw new QzdbException(ErrorCode.UNSUPPORTED,
                        "Unsupported HeaderVersion: " + fmtVer + " (QZDB requires version 1, see FORMAT.md §10.1)");
            }

            // VersionMask（偏移 6）：文件级 one-hot 档次位掩码，权威档次信号（FORMAT §3.1）。
            versionMask = readU16(data, 6);

            flags = readU16(data, 8);
            hasV4 = (flags & 1) != 0;
            hasV6 = (flags & 2) != 0;
            v4Node24 = (flags & 0x10) != 0;
            v6Node24 = (flags & 0x20) != 0;

            int v6Bits = data.get(11) & 0xFF;
            if (v6Bits == 0) v6Bits = 16;
            if (v6Bits < 8 || v6Bits > 20) {
                throw new QzdbException(ErrorCode.INVALID_PARAM, "v6JumpBits out of range [8,20]: " + v6Bits);
            }
            this.v6JumpBits = v6Bits;

            poolCount = data.get(12) & 0xFF;
            poolIdxSize = data.get(13) & 0xFF;
            if (poolIdxSize != 2 && poolIdxSize != 3) {
                throw new QzdbException(ErrorCode.INVALID_PARAM, "poolIdxSize must be 2 or 3, got " + poolIdxSize);
            }
            buildDate = readU32(data, 32);
            rowCount = readU32(data, 20);
            storedCrc = readU32(data, 16) & 0xFFFFFFFFL;

            int hs = readU32(data, 36);
            if (hs != HEADER_SIZE) {
                throw new QzdbException(ErrorCode.BAD_HEADER, "Unexpected header size: " + hs);
            }

            offRowSchema = readU64(data, 40);
            offGroupSchema = readU64(data, 48);
            offV4Jump = readU64(data, 64);
            offV4Nodes = readU64(data, 72);
            offV6Jump = readU64(data, 80);
            offV6Nodes = readU64(data, 88);
            offIPRow = readU64(data, 96);
            offGeoEntries = readU64(data, 104);
            offPools = readU64(data, 136);
            offMeta = readU64(data, 144);

            v4NodeCount = readU32(data, 152);
            v6NodeCount = readU32(data, 156);

            int rs = readU32(data, 160);
            if (rs < 1 || rs > 64) {
                throw new QzdbException(ErrorCode.INVALID_PARAM, "ipRowSize out of range [1,64]: " + rs);
            }
            ipRowSize = rs;

            int gCount = readU32(data, 164);
            if (gCount < 1 || gCount > 255) {
                throw new QzdbException(ErrorCode.INVALID_PARAM, "geoEntryGroupCount out of range [1,255]: " + gCount);
            }
            geoEntryGroupCount = gCount;
        }

        private void parseSectionBounds() throws QzdbException {
            int v4NodeSize = v4Node24 ? 6 : 8;
            int v6NodeSize = v6Node24 ? 6 : 8;
            checkSection("v4_jump", offV4Jump, 65536L * 4);
            checkSection("v4_nodes", offV4Nodes, (long) v4NodeCount * v4NodeSize);
            checkSection("v6_jump", offV6Jump, (1L << v6JumpBits) * 4);
            checkSection("v6_nodes", offV6Nodes, (long) v6NodeCount * v6NodeSize);
            checkSection("ip_row", offIPRow, (long) rowCount * ipRowSize);
            // 变长区段仅能校验起点（内容长度在各自解析处再逐步校验）；负值一律拒绝，避免后续 (int) 强转成任意下标
            if (offGeoEntries < 0 || offGeoEntries >= dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Section geo_entries out of bounds: " + offGeoEntries);
            }
            if (offPools < 0 || offPools >= dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Section pools out of bounds: " + offPools);
            }
            if (offMeta < 0 || offMeta > dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Section meta out of bounds: " + offMeta);
            }
            if (offRowSchema < 0 || offRowSchema > dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Section row_schema out of bounds: " + offRowSchema);
            }
            if (offGroupSchema < 0 || offGroupSchema > dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Section group_schema out of bounds: " + offGroupSchema);
            }
            if (hasV4 && offV4Jump <= 0) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Flags indicate V4 data but V4 jump offset is zero");
            }
            if (hasV4 && v4NodeCount > 0 && offV4Nodes <= 0) {
                throw new QzdbException(ErrorCode.CORRUPTED, "V4 node count > 0 but V4 nodes offset is zero");
            }
            if (hasV6 && offV6Jump <= 0) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Flags indicate V6 data but V6 jump offset is zero");
            }
            if (hasV6 && v6NodeCount > 0 && offV6Nodes <= 0) {
                throw new QzdbException(ErrorCode.CORRUPTED, "V6 node count > 0 but V6 nodes offset is zero");
            }
            if (offIPRow <= 0) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Missing IPRow section (offsetIPRow == 0)");
            }
        }

        private void parseRowSchema() throws QzdbException {
            int geoW = 3, asnW = 3, usageW = 0;
            int geoOff = 0, asnOff = 3, usageOff = 6;
            if (offRowSchema > 0) {
                if (offRowSchema > Integer.MAX_VALUE || offRowSchema > dataLen || dataLen - offRowSchema < 4) {
                    throw new QzdbException(ErrorCode.CORRUPTED, "RowSchema header out of bounds");
                }
                int sp = (int) offRowSchema;
                int fCount = data.get(sp) & 0xFF;
                int stride = data.get(sp + 1) & 0xFF;
                if (fCount < 1 || fCount > 8) {
                    throw new QzdbException(ErrorCode.CORRUPTED, "Invalid RowSchema field count: " + fCount);
                }
                if (stride != ipRowSize) {
                    throw new QzdbException(ErrorCode.CORRUPTED, "RowSchema stride mismatch: " + stride + " != " + ipRowSize);
                }
                long required = 4L + (long) fCount * 4L;
                if (required > dataLen - offRowSchema) {
                    throw new QzdbException(ErrorCode.CORRUPTED, "RowSchema fields truncated");
                }
                int g2 = 0, a2 = 0, u2 = 0;
                int go2 = 0, ao2 = 0, uo2 = 0;
                int seenMask = 0;
                boolean[] used = new boolean[stride];
                int wpos = sp + 4;
                for (int i = 0; i < fCount; i++) {
                    int fid = data.get(wpos) & 0xFF;
                    int w = data.get(wpos + 1) & 0xFF;
                    int foff = data.get(wpos + 2) & 0xFF;
                    if (w < 1 || w > 4 || foff + w > stride) {
                        throw new QzdbException(ErrorCode.CORRUPTED, "Invalid RowSchema field width/offset: width=" + w + ", offset=" + foff);
                    }
                    for (int b = foff; b < foff + w; b++) {
                        if (used[b]) {
                            throw new QzdbException(ErrorCode.CORRUPTED, "Overlapping RowSchema field offset: " + foff);
                        }
                        used[b] = true;
                    }
                    if (fid < 8) {
                        int bit = 1 << fid;
                        if ((seenMask & bit) != 0) {
                            throw new QzdbException(ErrorCode.CORRUPTED, "Duplicate RowSchema field id: " + fid);
                        }
                        seenMask |= bit;
                    }
                    if (fid == 0) { g2 = w; go2 = foff; }
                    else if (fid == 1) { a2 = w; ao2 = foff; }
                    else if (fid == 2) { u2 = w; uo2 = foff; }
                    wpos += 4;
                }
                if (g2 <= 0) {
                    throw new QzdbException(ErrorCode.CORRUPTED, "RowSchema missing geo field");
                }
                geoW = g2;
                asnW = a2;
                usageW = u2;
                geoOff = go2;
                asnOff = ao2;
                usageOff = uo2;
            }
            rowGeoWidth = geoW;
            rowAsnWidth = asnW;
            rowUsageWidth = usageW;
            rowGeoOffset = geoOff;
            rowAsnOffset = asnOff;
            rowUsageOffset = usageOff;
        }

        private void parseGroups() throws QzdbException {
            long[] headerGeoOffsets = new long[4];
            for (int i = 0; i < 4; i++) {
                headerGeoOffsets[i] = readU48(data, 168 + i * 6);
            }

            if (offGeoEntries <= 0) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Missing GeoEntry section (offsetGeoEntries == 0)");
            }
            int gmOff = (int) offGeoEntries;
            if (gmOff + 1 > dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "GroupMetadataTable out of bounds");
            }
            int tableGroups = data.get(gmOff) & 0xFF;
            gmOff += 1;

            int groups = Math.min(tableGroups, geoEntryGroupCount);
            if (groups > 4) groups = 4;
            if (groups < 1) {
                throw new QzdbException(ErrorCode.CORRUPTED, "GroupMetadataTable groupCount is 0");
            }
            if (groupIndex < 0 || groupIndex >= groups) {
                throw new QzdbException(ErrorCode.INVALID_PARAM,
                        "groupIndex out of range [0," + (groups - 1) + "]: " + groupIndex);
            }
            if (gmOff + (long) groups * 7 > dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "GroupMetadataTable truncated");
            }
            this.actualGroups = groups;
            groupFieldCounts = new int[groups];
            groupEntryCounts = new long[groups];
            groupEntryOffsets = new long[groups];
            groupDimMasks = new int[groups];
            groupStrides = new int[groups];
            groupFieldWidths = new int[groups][];
            groupFieldOffsets = new int[groups][];
            groupFieldNative = new boolean[groups][];
            groupFieldNativeType = new int[groups][];
            groupIds = new int[groups];

            for (int gi = 0; gi < groups; gi++) {
                groupFieldCounts[gi] = data.get(gmOff) & 0xFF;
                gmOff += 1;
                groupEntryCounts[gi] = readU32(data, gmOff) & 0xFFFFFFFFL;
                gmOff += 4;
                groupDimMasks[gi] = readU16(data, gmOff);
                gmOff += 2;
                groupEntryOffsets[gi] = offGeoEntries + headerGeoOffsets[gi];
            }

            parseGroupSchema(groups);

            // 兜底（stride = fieldCount × poolIdxSize，§9.4）+ 不变量对齐 + 段边界校验
            for (int g = 0; g < groups; g++) {
                int fc = groupFieldCounts[g];
                if (groupFieldWidths[g] == null || groupFieldWidths[g].length != fc) {
                    int[] w = new int[fc];
                    int[] o = new int[fc];
                    java.util.Arrays.fill(w, poolIdxSize);
                    for (int i = 0; i < fc; i++) o[i] = i * poolIdxSize;
                    groupStrides[g] = fc * poolIdxSize;
                    groupFieldWidths[g] = w;
                    groupFieldOffsets[g] = o;
                    groupFieldNative[g] = new boolean[fc];
                    groupFieldNativeType[g] = new int[fc];
                }
                if (groupEntryCounts[g] > 0) {
                    long totalBytes = groupEntryCounts[g] * (long) groupStrides[g];
                    if (totalBytes < 0 || groupEntryOffsets[g] < 0 || groupEntryOffsets[g] > dataLen
                            || totalBytes > dataLen - groupEntryOffsets[g]) {
                        throw new QzdbException(ErrorCode.CORRUPTED,
                                "Section group_" + g + "_entries out of bounds");
                    }
                }
            }
        }

        private void parseGroupSchema(int groups) throws QzdbException {
            if (offGroupSchema <= 0) return;
            if (offGroupSchema + 2 > dataLen) {
                throw new QzdbException(ErrorCode.CORRUPTED, "Group schema header is out of bounds");
            }
            int sp = (int) offGroupSchema;
            int gsGroupCount = readU16(data, sp);
            sp += 2;
            if (gsGroupCount < groups) {
                throw new QzdbException(ErrorCode.CORRUPTED,
                        "Group schema covers " + gsGroupCount + " groups, metadata declares " + groups);
            }
            int maxGsGroups = Math.min(gsGroupCount, groups);
            for (int gi = 0; gi < maxGsGroups; gi++) {
                if (sp + 16 > dataLen) {
                    throw new QzdbException(ErrorCode.CORRUPTED, "Group schema is truncated");
                }
                groupIds[gi] = readU16(data, sp);
                sp += 2;
                int fldCount = readU16(data, sp);
                sp += 2;
                sp += 4;
                long stride = readU32(data, sp) & 0xFFFFFFFFL;
                sp += 4;
                sp += 4;
                if (fldCount < 1 || fldCount > 255 || sp + (long) fldCount * 12 > dataLen) {
                    throw new QzdbException(ErrorCode.CORRUPTED,
                            "Invalid GROUP_SCHEMA field count for group " + gi + ": " + fldCount);
                }
                if (fldCount != groupFieldCounts[gi]) {
                    throw new QzdbException(ErrorCode.CORRUPTED,
                            "GROUP_SCHEMA group " + gi + " fieldCount " + fldCount
                                    + " != metadata fieldCount " + groupFieldCounts[gi]);
                }
                if (stride < 1 || stride > 4096 || stride > dataLen) {
                    throw new QzdbException(ErrorCode.CORRUPTED,
                            "Invalid GROUP_SCHEMA stride for group " + gi + ": " + stride);
                }
                int[] widths = new int[fldCount];
                int[] offsets = new int[fldCount];
                boolean[] natives = new boolean[fldCount];
                int[] natTypes = new int[fldCount];
                for (int fi = 0; fi < fldCount; fi++) {
                    sp += 2;
                    int w = data.get(sp) & 0xFF;
                    sp += 1;
                    int fieldFlags = data.get(sp) & 0xFF;
                    sp += 1;
                    long offset = readU32(data, sp) & 0xFFFFFFFFL;
                    sp += 4;
                    sp += 4;
                    boolean nativeField = (fieldFlags & 0x01) != 0;
                    int nativeType = (fieldFlags >> 1) & 0x03;
                    boolean validWidth = nativeField
                            ? (nativeType == 0 ? w >= 1 && w <= 4
                            : nativeType == 1 && (w == 4 || w == 8))
                            : w >= 1 && w <= 4;
                    if (!validWidth || offset > Integer.MAX_VALUE || offset + w > stride) {
                        throw new QzdbException(ErrorCode.CORRUPTED,
                                "Invalid GROUP_SCHEMA field " + gi + "/" + fi
                                        + " width/offset: " + w + "/" + offset);
                    }
                    natives[fi] = nativeField;
                    natTypes[fi] = nativeType;
                    widths[fi] = w;
                    offsets[fi] = (int) offset;
                }
                groupStrides[gi] = (int) stride;
                groupFieldWidths[gi] = widths;
                groupFieldOffsets[gi] = offsets;
                groupFieldNative[gi] = natives;
                groupFieldNativeType[gi] = natTypes;
            }
        }

        /**
         * 从文件的自描述信息解析出版本档次与字段名。
         * <p>
         * 两个答案都只来自文件自己声明的内容，优先级在 8 种 SDK 中完全一致（FORMAT §10.3）：
         * <pre>
         *   edition      1. GROUP_SCHEMA.groupId / Header.VersionMask 的 one-hot 位
         *                2. Metadata primary_version，或只有一项的 version_list
         *                3. 字段数唯一匹配（兜底）
         *                4. ""（unknown）—— 判定不出就不臆造
         *   fieldNames   1. Metadata field_names（基数与该组一致时）
         *                2. 已知档次且基数一致时用规范表
         *                3. field_0..field_N-1 占位符
         * </pre>
         * {@link QzdbReader#getEditionSource()} / {@link QzdbReader#getFieldNamesSource()}
         * 报告命中了哪条规则，调用方可据此区分「文件里读出来的」与「SDK 补出来的」。
         */
        private void parseMetadata() throws QzdbException {
            String metaVersion = "";
            String metaDesc = "";
            String metaPrimary = "";
            String metaDataMonth = "";
            String metaScope = "";
            String[] metaFields = null;
            if ((flags & 4) != 0 && offMeta > 0 && offMeta + 4 <= dataLen) {
                int cursor = (int) offMeta;
                while (cursor + 4 <= dataLen) {
                    int type = data.get(cursor) & 0xFF;
                    int length = readU16(data, cursor + 2);
                    if (type == 0 || length == 0) break;
                    if (cursor + 4L + length > dataLen) break;
                    String val = readUtf8(data, cursor + 4, length);
                    switch (type) {
                        case 1 -> metaVersion = val;
                        case 2 -> metaFields = splitFieldNames(val);
                        case 3 -> metaDesc = val;
                        case 4 -> metaPrimary = val;
                        case 5 -> metaDataMonth = val; // v2.4：数据期号（权威）
                        case 6 -> metaScope = val;     // v2.4：数据覆盖范围（权威）
                        default -> { /* 未知 type 按设计跳过（FORMAT §8.1） */ }
                    }
                    cursor += 4 + length;
                }
            }
            this.version = metaVersion;
            this.description = metaDesc;

            // --- 逐组解析 edition + 字段名 ---------------------------------------
            groupFieldNames = new String[actualGroups][];
            String[] groupEditions = new String[actualGroups];
            String[] groupEditionSources = new String[actualGroups];
            String[] groupNameSources = new String[actualGroups];

            for (int g = 0; g < actualGroups; g++) {
                int nFields = groupFieldCounts[g];

                // edition：先用本组自己的掩码，再回落到文件级掩码
                int mask = groupIds[g] != 0 ? groupIds[g] : versionMask;
                String edition = editionFromMask(mask);
                String source = EDITION_SOURCE_VERSION_MASK;
                if (edition.isEmpty()) {
                    edition = metaPrimary.trim();
                    if (edition.isEmpty()) {
                        String single = singleVersionToken(metaVersion);
                        if (single != null) edition = single;
                    }
                    if (!edition.isEmpty()) source = EDITION_SOURCE_METADATA;
                }
                if (edition.isEmpty()) {
                    String byCount = EDITION_BY_FIELD_COUNT.get(nFields);
                    edition = byCount == null ? "" : byCount;
                    source = edition.isEmpty() ? EDITION_SOURCE_UNKNOWN : EDITION_SOURCE_INFERRED;
                }

                // 字段名
                String[] names;
                String namesSource;
                if (metaFields != null && metaFields.length == nFields) {
                    names = metaFields.clone();
                    namesSource = FIELD_NAMES_SOURCE_METADATA;
                } else {
                    String[] canonical = EDITION_FIELD_NAMES.get(edition);
                    if (canonical != null && canonical.length == nFields) {
                        names = canonical.clone();
                        namesSource = FIELD_NAMES_SOURCE_EDITION;
                    } else {
                        names = new String[nFields];
                        for (int i = 0; i < nFields; i++) names[i] = "field_" + i;
                        namesSource = FIELD_NAMES_SOURCE_SYNTHETIC;
                    }
                }

                groupFieldNames[g] = names;
                groupEditions[g] = edition;
                groupEditionSources[g] = source;
                groupNameSources[g] = namesSource;
            }

            int gi = (groupIndex >= 0 && groupIndex < actualGroups) ? groupIndex : 0;
            this.fieldNames = groupFieldNames[gi];
            this.edition = groupEditions[gi];
            this.editionSource = groupEditionSources[gi];
            this.fieldNamesSource = groupNameSources[gi];
            this.normalizedFieldMap = GeoInfo.buildNormalizedMap(this.fieldNames);
            this.exactFieldMap = GeoInfo.buildExactMap(this.fieldNames);
            this.numericFieldFlags = new boolean[fieldNames.length];
            for (int i = 0; i < fieldNames.length; i++) {
                numericFieldFlags[i] = GeoInfo.isNumericFieldName(fieldNames[i]);
            }

            repairDimMasks();

            // 数据期号 / 覆盖范围（FORMAT §8.2）：Metadata TLV type=5(data_month)、
            // type=6(scope) 为权威来源；Header BuildDate 仅作回落，buildTimeStr 始终取自它。
            if (buildDate > 0) {
                int y = buildDate / 10000;
                int m = (buildDate / 100) % 100;
                int dd = buildDate % 100;
                this.buildTimeStr = String.format(Locale.US, "%04d-%02d-%02d", y, m, dd);
            } else {
                this.buildTimeStr = "";
            }
            if (!metaDataMonth.isEmpty()) {
                this.dataMonth = metaDataMonth;
            } else if (buildDate > 0) {
                this.dataMonth = String.format(Locale.US, "%04d-%02d", buildDate / 10000, (buildDate / 100) % 100);
            } else {
                this.dataMonth = "";
            }

            this.scope = metaScope;
        }

        /**
         * dimensionMask 缺失时的重建（§5.4 / §6.2）。
         * <p>
         * 现行格式的合法文件在 GroupMetadataTable 里一定存了非 0 的 dimensionMask，所以这里通常什么都不做。
         * 某组的 mask 为 0（畸形/历史文件）时，只从该组<em>解析出来的字段名</em>推导——
         * 绝不看 fieldId（那只是槽位序号 0..N-1，不带跨档语义），也绝不看组下标
         * （真实的 asn 库把 asn 组放在 GroupMetadataTable 下标 0 且存了 0x02，按下标判定必错）。
         */
        private void repairDimMasks() {
            final String asnKey = GeoInfo.normalizeKey("asn");
            for (int g = 0; g < actualGroups; g++) {
                if (groupDimMasks[g] != 0) continue;
                boolean hasAsn = false;
                String[] names = groupFieldNames[g];
                if (names != null) {
                    for (String fn : names) {
                        if (asnKey.equals(GeoInfo.normalizeKey(fn))) {
                            hasAsn = true;
                            break;
                        }
                    }
                }
                groupDimMasks[g] = hasAsn ? 0x02 : 0x01;
            }
        }

        /** version_list 只有一项时返回该项，否则返回 null（多项无法定位单一档次）。 */
        private static String singleVersionToken(String versionList) {
            if (versionList == null || versionList.isEmpty()) return null;
            String only = null;
            for (String part : versionList.split(",")) {
                String t = part.trim();
                if (t.isEmpty()) continue;
                if (only != null) return null; // 超过一项
                only = t;
            }
            return only;
        }



        /**
         * 区段边界校验（Fail-Closed）。
         * off 源自 Header 的 u64，攻击者可控：负值（u64 高位置 1 后转 long）与 off+size 溢出都必须先行拒绝，
         * 因此这里使用溢出安全形式 {@code size > dataLen - off} 而非 {@code off + size > dataLen}。
         */
        private void checkSection(String name, long off, long size) throws QzdbException {
            if (off < 0 || size < 0 || (off > 0 && (off > dataLen || size > dataLen - off))) {
                throw new QzdbException(ErrorCode.CORRUPTED,
                        "Section " + name + " out of bounds: off=" + off + " size=" + size + " fileLen=" + dataLen);
            }
        }

        private static String[] splitFieldNames(String raw) {
            String s = raw.trim();
            if (s.isEmpty()) return null;
            String[] parts = (s.indexOf('|') >= 0 ? s.split("\\|") : s.split(","));
            for (int i = 0; i < parts.length; i++) parts[i] = parts[i].trim();
            return parts;
        }

        private String[][][] parsePools() {
            String[][][] result = new String[actualGroups][][];
            if (offPools <= 0) {
                for (int g = 0; g < actualGroups; g++) {
                    result[g] = new String[groupFieldCounts[g]][];
                    for (int f = 0; f < groupFieldCounts[g]; f++) result[g][f] = new String[0];
                }
                return result;
            }
            long poolCursor = offPools;
            long poolEnd = offMeta > 0 ? offMeta : dataLen;

            for (int g = 0; g < actualGroups; g++) {
                int fieldCount = groupFieldCounts[g];
                String[][] groupPoolList = new String[fieldCount][];
                boolean[] natives = groupFieldNative[g];

                for (int f = 0; f < fieldCount; f++) {
                    if (natives != null && f < natives.length && natives[f]) {
                        groupPoolList[f] = new String[0]; // 原生标量字段无池（§6.6）
                        continue;
                    }
                    if (poolCursor + 4 > poolEnd) {
                        throw new QzdbException(ErrorCode.CORRUPTED,
                                "String pool " + g + "/" + f + " header exceeds POOLS section");
                    }
                    long count = readU32(data, (int) poolCursor) & 0xFFFFFFFFL;
                    poolCursor += 4;
                    if (offRowSchema > 0) {
                        poolCursor += 4; // poolSizeBytes（当前构建器在含 ROW_SCHEMA 的 v1 文件中写入）
                    }
                    if (count > MAX_POOL_COUNT) {
                        throw new QzdbException(ErrorCode.CORRUPTED,
                                "String pool " + g + "/" + f + " count " + count + " exceeds limit");
                    }
                    if (count == 0) {
                        groupPoolList[f] = new String[0];
                        continue;
                    }
                    int cnt = (int) count;
                    long offsetsStart = poolCursor;
                    long stringDataStart = poolCursor + (count + 1) * 4;
                    if (stringDataStart > poolEnd) {
                        throw new QzdbException(ErrorCode.CORRUPTED,
                                "String pool " + g + "/" + f + " offset table exceeds POOLS section");
                    }

                    // 偏移表是"累积"结构：offsets[i+1] >= offsets[i]，末项 tail 即字符串区总字节数。
                    // 必须显式强制单调不减 —— 否则伪造文件可让每个 offset 段都横跨整个区域，
                    // count 个 × 区域长度的解码量会放大成 GB 级分配（实测 13.9 万项 × 11 MB ≈ 7.2 GB → OOM）。
                    // 有了 start >= prevEnd && end <= tail，各段互不重叠且落在 [0, tail]，总解码量必 <= tail <= avail。
                    long avail = dataLen - stringDataStart;
                    long tail = readU32(data, (int) (offsetsStart + count * 4)) & 0xFFFFFFFFL;
                    if (tail > avail) {
                        throw new QzdbException(ErrorCode.CORRUPTED,
                                "String pool " + g + "/" + f + " tail " + tail + " exceeds available " + avail);
                    }

                    String[] strings = new String[cnt];
                    String[] gNames = (groupFieldNames != null && g < groupFieldNames.length) ? groupFieldNames[g] : null;
                    boolean isUsage = gNames != null && f < gNames.length && gNames[f] != null
                            && "usagetype".equals(GeoInfo.normalizeKey(gNames[f]));
                    long prevEnd = 0;
                    for (int i = 0; i < cnt; i++) {
                        long start = readU32(data, (int) (offsetsStart + (long) i * 4)) & 0xFFFFFFFFL;
                        long end = readU32(data, (int) (offsetsStart + (long) (i + 1) * 4)) & 0xFFFFFFFFL;
                        if (start < prevEnd || end < start || end > tail) {
                            throw new QzdbException(ErrorCode.CORRUPTED,
                                    "String pool " + g + "/" + f + " has invalid offsets[" + i + "]=["
                                            + start + ", " + end + "] (prev=" + prevEnd + ", tail=" + tail + ")");
                        }
                        prevEnd = end;
                        String val = (end == start) ? "" : readUtf8(data, (int) (stringDataStart + start), (int) (end - start));
                        if (isUsage && "Unknown".equals(val)) {
                            val = "";
                        }
                        strings[i] = val;
                    }
                    groupPoolList[f] = strings;
                    poolCursor = stringDataStart + tail;
                }
                result[g] = groupPoolList;
            }
            return result;
        }

        /**
         * 按 entryId 解包一行 GeoEntry。fieldFilter 为 null 时返回全字段（共享快照级归一化索引，零额外哈希构建）。
         * <p>
         * 全字段结果经 per-snapshot 无锁缓存复用；字段投影命中缓存时直接提取，未命中时仅解码所请求的字段，
         * 避免解包全部 25 个字段且不污染全字段缓存。
         */
        GeoInfo extractGeoInfo(int entryId, String[] fieldFilter, int[] filterIndices) {
            if (entryId <= 0 || entryId >= groupEntryCounts[groupIndex]) {
                return null;
            }

            if (fieldFilter == null) {
                return decodeFullCached(entryId);
            }

            GeoInfo full = getCachedFull(entryId);
            if (full != null) {
                // 字段投影模式（§9.6：未知字段补空串，不抛异常）——从已缓存的全字段结果提取
                // 只读取用，零拷贝；full 来自跨线程共享的解码缓存，不得写入。
                String[] fullValues = full.valuesRaw();
                String[] values = new String[fieldFilter.length];
                for (int i = 0; i < fieldFilter.length; i++) {
                    int origIdx = filterIndices != null ? filterIndices[i] : fieldIndexCore(this, fieldFilter[i]);
                    values[i] = (origIdx < 0 || origIdx >= fullValues.length) ? "" : fullValues[origIdx];
                }
                return new GeoInfo(fieldFilter.clone(), values, null, null, null);
            }

            return decodeFilteredDirect(entryId, fieldFilter, filterIndices);
        }

        private GeoInfo getCachedFull(int entryId) {
            int slot = (entryId & 0x7FFFFFFF) & (GEO_CACHE_CAP - 1);
            CacheEntry cached = geoCache.get(slot);
            return (cached != null && cached.entryId() == entryId) ? cached.value() : null;
        }

        private GeoInfo decodeFilteredDirect(int entryId, String[] fieldFilter, int[] filterIndices) {
            final int gi = groupIndex;
            final long entryOff = groupEntryOffsets[gi] + (long) entryId * groupStrides[gi];
            if (entryOff < 0 || entryOff + groupStrides[gi] > dataLen) {
                return null; // 越界防护（损坏文件 fail-safe）
            }

            final int fc = groupFieldCounts[gi];
            final int[] widths = groupFieldWidths[gi];
            final int[] offsets = groupFieldOffsets[gi];
            final boolean[] natives = groupFieldNative[gi];
            final int[] natTypes = groupFieldNativeType[gi];
            final String[][] groupPoolList = pools[gi];

            String[] values = new String[fieldFilter.length];
            for (int i = 0; i < fieldFilter.length; i++) {
                int origIdx = filterIndices != null ? filterIndices[i] : fieldIndexCore(this, fieldFilter[i]);
                if (origIdx < 0 || origIdx >= fc) {
                    values[i] = "";
                } else {
                    values[i] = readFieldValue(entryOff, origIdx, widths, offsets, natives, natTypes, groupPoolList);
                }
            }
            return new GeoInfo(fieldFilter.clone(), values, null, null, null);
        }

        /** 无锁读取/填充 per-snapshot 全字段 GeoInfo 缓存（direct-indexed, single-slot, 碰撞即淘汰重算）。 */
        private GeoInfo decodeFullCached(int entryId) {
            int slot = (entryId & 0x7FFFFFFF) & (GEO_CACHE_CAP - 1);
            CacheEntry cached = geoCache.get(slot);
            if (cached != null && cached.entryId() == entryId) {
                return cached.value();
            }
            GeoInfo decoded = decodeFull(entryId);
            if (decoded != null) {
                geoCache.set(slot, new CacheEntry(entryId, decoded));
            }
            return decoded;
        }

        private GeoInfo decodeFull(int entryId) {
            final int gi = groupIndex;
            final int fc = groupFieldCounts[gi];
            final long entryOff = groupEntryOffsets[gi] + (long) entryId * groupStrides[gi];
            if (entryOff < 0 || entryOff + groupStrides[gi] > dataLen) {
                return null; // 越界防护（损坏文件 fail-safe）
            }

            final int[] widths = groupFieldWidths[gi];
            final int[] offsets = groupFieldOffsets[gi];
            final boolean[] natives = groupFieldNative[gi];
            final int[] natTypes = groupFieldNativeType[gi];
            final String[][] groupPoolList = pools[gi];

            String[] values = new String[fc];
            for (int fi = 0; fi < fc; fi++) {
                values[fi] = readFieldValue(entryOff, fi, widths, offsets, natives, natTypes, groupPoolList);
            }
            return new GeoInfo(fieldNames, values, normalizedFieldMap, numericFieldFlags, exactFieldMap);
        }

        private String readFieldValue(long entryOff, int fi, int[] widths, int[] offsets,
                                      boolean[] natives, int[] natTypes, String[][] groupPoolList) {
            int w = (fi < widths.length) ? widths[fi] : poolIdxSize;
            int fo = (fi < offsets.length) ? offsets[fi] : fi * poolIdxSize;
            if (fi < natives.length && natives[fi]) {
                int nt = fi < natTypes.length ? natTypes[fi] : 0;
                return readNativeValue(entryOff + fo, w, nt);
            }
            // fo 源自 GROUP_SCHEMA 的 u32，可能超出 stride/文件尾；查询期以空串降级，
            // 不让损坏文件把异常抛出 find() 之外（与 readNativeValue 的 fail-safe 语义保持一致）。
            long valPos = entryOff + fo;
            int need = w <= 1 ? 1 : (w == 2 ? 2 : (w == 3 ? 3 : 4));
            if (valPos < 0 || valPos > dataLen - need) {
                return "";
            }
            long valIdx = readUintWidthUnsigned(data, (int) valPos, w);
            if (fi < groupPoolList.length) {
                String[] pool = groupPoolList[fi];
                if (pool != null && valIdx < pool.length) {
                    return pool[(int) valIdx];
                }
            }
            return "";
        }

        /**
         * 单字段直读：按 entryId + 字段下标直接从 GeoEntry 读取，不构造 GeoInfo、
         * 不触碰解码缓存。字符串字段返回池内 String 引用（零分配）。
         */
        String readDecodedField(int entryId, int fi) {
            if (entryId <= 0 || entryId >= groupEntryCounts[groupIndex] || fi < 0
                    || fi >= groupFieldCounts[groupIndex]) {
                return null;
            }
            int stride = groupStrides[groupIndex];
            if (stride <= 0) return null;
            long entryOff = groupEntryOffsets[groupIndex] + (long) entryId * stride;
            if (entryOff < 0 || entryOff + stride > dataLen) return null;
            return readFieldValue(entryOff, fi, groupFieldWidths[groupIndex],
                    groupFieldOffsets[groupIndex], groupFieldNative[groupIndex],
                    groupFieldNativeType[groupIndex], pools[groupIndex]);
        }

        /** 原生标量字段解码（§6.6 / FORMAT §10.5 统一契约）：int 原样；float 走 formatNativeFloat。 */
        private String readNativeValue(long off, int fw, int nt) {
            int iOff = (int) off;
            if (iOff < 0 || iOff + fw > dataLen) return "";
            if (nt == 1) {
                if (fw == 4) {
                    return formatNativeFloat(Float.intBitsToFloat(readU32(data, iOff)));
                } else if (fw == 8) {
                    return formatNativeFloat(Double.longBitsToDouble(readU64(data, iOff)));
                }
            }
            long valNum = readUintWidth(data, iOff, fw) & 0xFFFFFFFFL;
            return String.valueOf(valNum);
        }

        String fileHashHex() {
            Long crc = canonicalCrc;
            if (crc == null) {
                synchronized (this) {
                    crc = canonicalCrc;
                    if (crc == null) {
                        crc = computeCanonicalCrc(data);
                        canonicalCrc = crc;
                    }
                }
            }
            // 刻意保留 String.format 而非换成 java.util.HexFormat（见 JDK 27 评估 §6 P2）：
            // HexFormat 在 Java 17 只有 byte[] 重载，没有"最小宽度补零"也没有
            // formatHex(long)，要凑出等价的 8 位小写补零得手写左补或再分配 8 字节数组。
            // 本方法每次 open 只算一次（结果记忆化在 canonicalCrc），换掉没有任何
            // 可测收益，却要承担输出格式漂移的风险。
            return String.format(Locale.US, "%08x", crc);
        }

        boolean verifyCrcNow() {
            return computeCanonicalCrc(data) == storedCrc;
        }

        /**
         * 确定性释放底层 mmap 视图（reloadBuffer/OpenBuffer 走的堆内 ByteBuffer 无映射，为空操作）。
         * <p>
         * 释放动作整体委托给 {@link MmapSource#close()}：JDK 22+ 走 FFM {@code Arena.close()}，
         * JDK 17~21 走 best-effort 的 {@code sun.misc.Unsafe.invokeCleaner}。
         * 判断依据必须是 {@link #source} 而不是 {@code data instanceof MappedByteBuffer}：
         * 后者对 Arena 视图同样为 true（DirectByteBufferR 继承自 MappedByteBuffer），
         * 会把已经释放过的 FFM 缓冲再次送去走 Unsafe 分支。
         * <p>
         * 安全前提：调用方必须保证没有其他线程正在这个快照上执行查询——释放一段仍在被
         * 并发读取的映射内存会导致 JVM 直接 native 崩溃（SIGSEGV），不是可恢复的 Java 异常。
         * 仅在所有分条引用计数归零且已标记 {@link #unmapPending} 时由 {@link #retire()} / {@link #releasePin()} 调用。
         */
        void unmapIfMapped() {
            MmapSource src = source;
            if (src == null) return;
            source = null;
            src.close();
        }
    }

    private final AtomicReference<Snapshot> activeSnapshot = new AtomicReference<>();

    /**
     * 标记旧快照退休：若无在途查询则立刻 unmap，若有在途查询则由最后一个
     * 退出查询的线程在 finally 中 releasePin() 归零后安全 unmap。
     */
    private void retireSnapshot(Snapshot old) {
        if (old != null) {
            old.retire();
        }
    }

    /**
     * QzdbReader 构建器。使用方式：
     * <pre>{@code
     *   QzdbReader reader = new QzdbReader.Builder(new File("ip.qzdb"))
     *       .verifyCrc(true)
     *       .groupIndex(0)
     *       .build();
     * }</pre>
     */
    public static class Builder {
        private File databaseFile;
        private byte[] bufferData;
        private int groupIndex = 0;
        private boolean verifyCrc = true;

        /** @param database 数据库文件路径 */
        public Builder(File database) {
            this.databaseFile = database;
        }

        /**
         * @param buffer 数据库字节（拷贝语义：内部 clone 传入数组，调用方可自由修改/释放原数组）
         */
        public Builder(byte[] buffer) {
            this.bufferData = buffer != null ? buffer.clone() : new byte[0];
        }

        /** @param stream 数据库输入流（读取全部字节） */
        public Builder(InputStream stream) throws IOException {
            this.bufferData = stream.readAllBytes();
        }

        /**
         * @param idx 版本组索引（0=主版本组，2=ASN 组等）
         * @return this（链式调用）
         */
        public Builder groupIndex(int idx) {
            this.groupIndex = idx;
            return this;
        }

        /**
         * @param enabled 是否开启 CRC32 校验（默认 true；仅 open 可关，reload 强制开启）
         * @return this（链式调用）
         */
        public Builder verifyCrc(boolean enabled) {
            this.verifyCrc = enabled;
            return this;
        }

        /**
         * 构建 QzdbReader 实例。
         *
         * @return 构建好的 QzdbReader
         * @throws QzdbException 文件不存在/CRC 失败/格式错误时抛出
         */
        public QzdbReader build() throws QzdbException {
            ByteBuffer buffer;
            MmapSource source = null;

            if (databaseFile != null) {
                if (!databaseFile.exists() || !databaseFile.canRead()) {
                    throw new QzdbException(ErrorCode.FILE_NOT_FOUND,
                            "Database file does not exist or is not readable: " + databaseFile.getAbsolutePath());
                }
                try {
                    source = MmapSource.open(databaseFile.toPath());
                    buffer = source.buffer();
                } catch (IllegalArgumentException e) {
                    throw new QzdbException(ErrorCode.INVALID_PARAM,
                            "Database file too large for single mapped buffer: " + databaseFile.length() + " bytes");
                } catch (IOException e) {
                    throw new QzdbException(ErrorCode.FILE_NOT_FOUND,
                            "Failed to read database file: " + databaseFile.getAbsolutePath(), e);
                }
            } else if (bufferData != null) {
                buffer = ByteBuffer.wrap(bufferData);
            } else {
                throw new QzdbException(ErrorCode.INVALID_PARAM, "Neither database file nor buffer was provided");
            }

            // 失败路径必须释放刚建立的映射。解析 / CRC 失败时若直接抛出，MmapSource（及其
            // Arena）就只剩 GC 可达性这一条释放途径——Arena 的 Cleaner 会在不确定的时刻兜底，
            // 但在此之前映射一直占着地址空间；Windows 上还会锁住该文件不让删除 / 替换。
            // 对"坏文件反复重试加载"的服务（健康检查轮询、配置热更新）这会持续堆积。
            try {
                Snapshot snapshot = new Snapshot(buffer, groupIndex, verifyCrc, source);
                QzdbReader reader = new QzdbReader();
                reader.activeSnapshot.set(snapshot);
                return reader;
            } catch (Throwable t) {
                if (source != null) source.close();
                throw t;
            }
        }
    }

    private QzdbReader() {
    }

    private Snapshot requireSnapshot() {
        Snapshot s = activeSnapshot.get();
        if (s == null) {
            throw new IllegalStateException("QzdbReader is closed");
        }
        return s;
    }

    /** 获取当前快照并固定引用计数；调用方必须在 finally 中调用 {@link Snapshot#releasePin()}。 */
    private Snapshot acquireSnapshot() {
        while (true) {
            Snapshot s = activeSnapshot.get();
            if (s == null) {
                throw new IllegalStateException("QzdbReader is closed");
            }
            if (s.tryPin()) {
                return s;
            }
        }
    }

    private Snapshot tryAcquireSnapshot() {
        while (true) {
            Snapshot s = activeSnapshot.get();
            if (s == null) return null;
            if (s.tryPin()) return s;
        }
    }

    // =========================================================================
    // 单条查询 API（所有入口共享同一套地址规范化与解析路径，见 SDK 规范 §5.3）
    // =========================================================================

    /**
     * 查询 IP 地址的地理信息。
     *
     * @param ipStr IP 地址字符串（IPv4 或 IPv6，支持 IPv4-mapped IPv6 自动降级）
     * @return 查询结果；未找到返回 {@link Optional#empty()}
     * @throws QzdbException IP 格式非法时抛出（错误码 {@link ErrorCode#INVALID_IP}）
     */
    public Optional<GeoInfo> find(String ipStr) {
        return findInternal(ipStr, null);
    }

    /**
     * 查询 {@link InetAddress} 的地理信息。
     *
     * @param addr InetAddress 实例（不可为 null）
     * @return 查询结果；未找到返回 {@link Optional#empty()}
     * @throws QzdbException addr 为 null 或 IP 格式非法时抛出
     */
    public Optional<GeoInfo> find(InetAddress addr) {
        if (addr == null) {
            throw new QzdbException(ErrorCode.INVALID_IP, "InetAddress cannot be null");
        }
        Snapshot snap = acquireSnapshot();
        try {
            byte[] raw = addr.getAddress();
            int rowId = lookupRowIdFromBytes(snap, raw);
            return resolveRow(snap, rowId, null);
        } finally {
            snap.releasePin();
        }
    }

    /**
     * 查询 IPv4 uint32 的地理信息。
     *
     * @param ipInt IPv4 地址的 uint32 值（如 0x01020304 = 1.2.3.4）
     * @return 查询结果；未找到返回 {@link Optional#empty()}
     */
    public Optional<GeoInfo> findUint(int ipInt) {
        Snapshot snap = acquireSnapshot();
        try {
            int rowId = lookupRowIdUintInternal(snap, ipInt);
            return resolveRow(snap, rowId, null);
        } finally {
            snap.releasePin();
        }
    }

    /**
     * 查询字节数组形式的 IP 地址的地理信息。
     *
     * @param ip16 4 字节 IPv4 网络序地址，或 16 字节网络序地址（IPv6；
     *             前 10 字节为 0 且第 10-11 字节为 0xFF 时按 IPv4-mapped 降级）
     * @return 查询结果；未找到返回 {@link Optional#empty()}
     * @throws QzdbException 数组为 null 或长度非法时抛出
     */
    public Optional<GeoInfo> findBytes(byte[] ip16) {
        if (ip16 == null) {
            throw new QzdbException(ErrorCode.INVALID_IP, "IP bytes array cannot be null");
        }
        Snapshot snap = acquireSnapshot();
        try {
            int rowId = lookupRowIdFromBytes(snap, ip16);
            if (rowId < 0) {
                throw new QzdbException(ErrorCode.INVALID_IP, "Invalid IP byte array length: " + ip16.length);
            }
            return resolveRow(snap, rowId, null);
        } finally {
            snap.releasePin();
        }
    }

    /**
     * 字段投影查询：只解析指定字段，减少不必要的池读取开销。
     *
     * @param ipStr  IP 地址字符串
     * @param fields 要查询的字段名（归一化匹配，大小写/下划线不敏感）；null 或空数组等价于 {@link #find(String)}
     * @return 查询结果（GeoInfo 仅包含 fields 指定的字段）；未找到返回 {@link Optional#empty()}
     * @throws QzdbException IP 格式非法时抛出
     */
    public Optional<GeoInfo> findFields(String ipStr, String[] fields) {
        if (fields == null || fields.length == 0) {
            return find(ipStr);
        }
        return findInternal(ipStr, fields);
    }

    /**
     * 字段名 → 文件内下标（归一化匹配）；未知字段返回 -1。零分配：已归一化名字直接
     * 查哈希表，含 '_'/'-'/大写的名字退化为一次性 O(字段数) 扫描。
     */
    public int fieldIndex(String field) {
        Snapshot snap = acquireSnapshot();
        try {
            return fieldIndexCore(snap, field);
        } finally {
            snap.releasePin();
        }
    }

    private static int fieldIndexCore(Snapshot snap, String field) {
        if (field == null || field.isEmpty()) return -1;
        boolean alreadyNormalized = true;
        for (int i = 0; i < field.length(); i++) {
            char c = field.charAt(i);
            if (c == '_' || c == '-' || (c >= 'A' && c <= 'Z')) { alreadyNormalized = false; break; }
        }
        if (alreadyNormalized) {
            Integer idx = snap.normalizedFieldMap.get(field);
            return idx == null ? -1 : idx;
        }
        String[] names = snap.fieldNames;
        for (int i = 0; i < names.length; i++) {
            if (normalizedEquals(field, names[i])) return i;
        }
        return -1;
    }

    /** 零分配归一化比较（小写化并忽略 '_'/'-'）。 */
    private static boolean normalizedEquals(String key, String target) {
        if (target == null) return false;
        int j = 0;
        for (int i = 0; i < key.length(); i++) {
            char c = key.charAt(i);
            if (c == '_' || c == '-') continue;
            if (c >= 'A' && c <= 'Z') c = (char) (c + 32);
            while (j < target.length() && (target.charAt(j) == '_' || target.charAt(j) == '-')) j++;
            if (j >= target.length()) return false;
            char t = target.charAt(j);
            if (t >= 'A' && t <= 'Z') t = (char) (t + 32);
            if (c != t) return false;
            j++;
        }
        while (j < target.length() && (target.charAt(j) == '_' || target.charAt(j) == '-')) j++;
        return j == target.length();
    }

    /**
     * 单字段直出：只返回指定字段，不构造 GeoInfo。命中缓存/字符串池时零分配；
     * 未命中或未知字段返回 null；非法 IP 抛 {@link QzdbException}（与 find 一致）。
     */
    public String findField(String ipStr, String field) {
        Snapshot snap = acquireSnapshot();
        try {
            int fi = fieldIndexCore(snap, field);
            if (fi < 0) return null;
            return findFieldByIndexOn(snap, ipStr, fi);
        } finally {
            snap.releasePin();
        }
    }

    /** 按预解析下标单字段直出（配合 {@link #fieldIndex(String)} 进入热循环）。 */
    public String findFieldByIndex(String ipStr, int fieldIndex) {
        if (fieldIndex < 0) return null;
        Snapshot snap = acquireSnapshot();
        try {
            return findFieldByIndexOn(snap, ipStr, fieldIndex);
        } finally {
            snap.releasePin();
        }
    }

    private static String findFieldByIndexOn(Snapshot snap, String ipStr, int fieldIndex) {
        int rowId = parseAndLookupRowId(snap, ipStr);
        int entryId = resolveEntryId(snap, rowId);
        if (entryId <= 0) return null;
        return snap.readDecodedField(entryId, fieldIndex);
    }

    /**
     * 查询并返回 pipe 分隔的结果字符串（格式：field1|field2|...|fieldN）。
     * 与其余 7 语言契约一致（API_CONTRACT §find_str）：非法 IP 与未命中均返回 ""。
     * 非法 IP 走无异常快速路径，避免构造异常栈。
     *
     * @param ipStr IP 地址字符串
     * @return pipe 分隔结果；未找到或 IP 非法返回空字符串 ""
     */
    public String findStr(String ipStr) {
        if (ipStr == null || ipStr.isEmpty()) return "";
        String ip = ipStr;
        Snapshot snap = acquireSnapshot();
        try {
            int rowId;
            if (ip.indexOf(':') >= 0) {
                byte[] bytes = V6_SCRATCH.get();
                if (!tryParseIPv6Into(ip, bytes)) return "";
                rowId = isV4MappedBytes(bytes)
                        ? lookupRowIdUintInternal(snap, v4FromMappedBytes(bytes))
                        : lookupV6Bytes(snap, bytes);
            } else {
                long v4 = tryParseIPv4Range(ip, 0, ip.length());
                if (v4 < 0) return "";
                rowId = lookupRowIdUintInternal(snap, (int) v4);
            }
            Optional<GeoInfo> info = resolveRow(snap, rowId, null);
            return info.map(GeoInfo::toPipeString).orElse("");
        } catch (QzdbException e) {
            return "";
        } finally {
            snap.releasePin();
        }
    }

    private Optional<GeoInfo> findInternal(String ipStr, String[] fieldFilter) {
        Snapshot snap = acquireSnapshot();
        try {
            return findOnSnapshot(snap, ipStr, fieldFilter);
        } finally {
            snap.releasePin();
        }
    }

    /**
     * 在已固定的快照上执行单条查询（校验 + 解析 + Trie + 解码）。
     * 批量路径复用同一快照，避免每条重复 acquire/releasePin 生命周期操作。
     * 三态语义与 {@link #find(String)} 完全一致：非法 IP 抛 {@link QzdbException}，
     * 未命中返回 empty。
     */
    private static Optional<GeoInfo> findOnSnapshot(Snapshot snap, String ipStr, String[] fieldFilter) {
        return resolveRow(snap, parseAndLookupRowId(snap, ipStr), fieldFilter);
    }

    /** 解析 IP 并走 Trie 得到 rowId（批量与单条共用的唯一解析入口）。非法 IP 抛异常。 */
    private static int parseAndLookupRowId(Snapshot snap, String ipStr) {
        if (ipStr == null || ipStr.isEmpty()) {
            throw new QzdbException(ErrorCode.INVALID_IP, "IP address string cannot be empty");
        }
        String ip = ipStr;
        if (ip.indexOf(':') >= 0) {
            byte[] bytes = V6_SCRATCH.get();
            parseIPv6Into(ip, bytes);
            return isV4MappedBytes(bytes)
                    ? lookupRowIdUintInternal(snap, v4FromMappedBytes(bytes))
                    : lookupV6Bytes(snap, bytes);
        }
        return lookupRowIdUintInternal(snap, parseIPv4Uint(ip));
    }

    /** rowId → IPRow → dimensionMask 选维（热路径唯一入口）。 */
    private static int resolveEntryId(Snapshot s, int rowId) {
        if (rowId <= 0 || rowId >= s.rowCount) return 0;
        long rOff = s.offIPRow + (long) rowId * s.ipRowSize;
        if (rOff < 0 || rOff + s.ipRowSize > s.dataLen) return 0;

        int geoId = readUintWidth(s.data, (int) (rOff + s.rowGeoOffset), s.rowGeoWidth);
        int asnId = s.rowAsnWidth > 0 ? readUintWidth(s.data, (int) (rOff + s.rowAsnOffset), s.rowAsnWidth) : 0;
        int usageId = s.rowUsageWidth > 0
                ? readUintWidth(s.data, (int) (rOff + s.rowUsageOffset), s.rowUsageWidth) : 0;

        int dimMask = s.groupDimMasks[s.groupIndex];
        if ((dimMask & 0x02) != 0) return asnId;
        if ((dimMask & 0x04) != 0) return usageId;
        return geoId;
    }

    /** rowId → GeoInfo（所有 find* 变体的唯一解码汇聚路径）。 */
    private static Optional<GeoInfo> resolveRow(Snapshot s, int rowId, String[] fieldFilter) {
        return resolveRow(s, rowId, fieldFilter, null);
    }

    private static Optional<GeoInfo> resolveRow(Snapshot s, int rowId, String[] fieldFilter, int[] filterIndices) {
        int entryId = resolveEntryId(s, rowId);
        if (entryId <= 0) {
            return Optional.empty();
        }
        return Optional.ofNullable(s.extractGeoInfo(entryId, fieldFilter, filterIndices));
    }

    // =========================================================================
    // 批量与流式 API（顺序执行，逐条保留三态语义，SDK 规范 §8）
    // =========================================================================

    /**
     * 批量顺序查询（SDK 内部不起线程池）。输入输出数组等长一一对应，逐条保留三态语义。
     * 整批只获取并固定一次快照（旧实现逐条 acquire/release，重复生命周期开销）。
     *
     * @param ips IP 地址列表；null 返回空列表
     * @return 与输入等长的 {@link BatchResult} 列表
     */
    public List<BatchResult> findBatch(List<String> ips) {
        if (ips == null) return java.util.Collections.emptyList();
        return findBatchInternal(ips, null);
    }

    /**
     * 批量字段投影查询（与 {@link #findBatch(List)} 共享单快照批量核心）。
     *
     * @param ips    IP 地址列表；null 返回空列表
     * @param fields 要查询的字段名（归一化匹配）；null/空数组等价于 {@link #findBatch(List)}
     * @return 与输入等长的 {@link BatchResult} 列表
     */
    public List<BatchResult> findBatchFields(List<String> ips, String[] fields) {
        if (ips == null) return java.util.Collections.emptyList();
        return findBatchInternal(ips, (fields == null || fields.length == 0) ? null : fields);
    }

    /**
     * 批量核心：整批 pin 一次快照、逐条查询。批内共享同一快照视图（与 C/Go 批量
     * 语义一致）；reader 在批中被 close/reload 不影响本批——引用计数保证快照存活。
     * reader 已关闭时与单条查询行为一致：acquireSnapshot 抛 {@link IllegalStateException}。
     */
    private List<BatchResult> findBatchInternal(List<String> ips, String[] fieldFilter) {
        List<BatchResult> results = new ArrayList<>(ips.size());
        Snapshot snap = acquireSnapshot();
        try {
            int[] filterIndices = null;
            if (fieldFilter != null) {
                filterIndices = new int[fieldFilter.length];
                for (int i = 0; i < fieldFilter.length; i++) {
                    filterIndices[i] = fieldIndexCore(snap, fieldFilter[i]);
                }
            }
            // 连续同 rowId 快路：相邻 IP 常落在同一 /24 → 同一 IPRow。GeoInfo
            // 为只读共享对象，直接复用上一条 Optional，跳过选维与解码缓存探查。
            int lastRowId = -1;
            Optional<GeoInfo> lastInfo = Optional.empty();
            for (String ip : ips) {
                try {
                    int rowId = parseAndLookupRowId(snap, ip);
                    Optional<GeoInfo> info;
                    if (rowId > 0 && rowId == lastRowId) {
                        info = lastInfo;
                    } else {
                        info = resolveRow(snap, rowId, fieldFilter, filterIndices);
                        lastRowId = rowId;
                        lastInfo = info;
                    }
                    results.add(new BatchResult(ip, info, null));
                } catch (QzdbException e) {
                    results.add(new BatchResult(ip, Optional.empty(), e));
                }
            }
        } finally {
            snap.releasePin();
        }
        return results;
    }

    /**
     * 流式惰性查询（Stream 惰性求值，不累积结果，内存占用恒定）。
     *
     * @param ips IP 地址流；null 返回空流
     * @return 惰性求值的 {@link BatchResult} 流
     */
    public Stream<BatchResult> findStream(Stream<String> ips) {
        if (ips == null) return Stream.empty();
        return ips.map(ip -> {
            try {
                Optional<GeoInfo> info = find(ip);
                return new BatchResult(ip, info, null);
            } catch (QzdbException e) {
                return new BatchResult(ip, Optional.empty(), e);
            }
        });
    }

    // =========================================================================
    // 低级行号 API
    // =========================================================================

    /**
     * 低级查询：只走 Trie 获取 row_id，不解包 GeoEntry。
     *
     * @param ipStr IP 地址字符串；null/空/非法格式返回 0
     * @return row_id（0 表示未找到或输入非法）
     */
    public int lookupRowId(String ipStr) {
        if (ipStr == null || ipStr.isEmpty()) return 0;
        String ip = ipStr;
        Snapshot snap = acquireSnapshot();
        try {
            if (ip.indexOf(':') >= 0) {
                byte[] bytes = V6_SCRATCH.get();
                if (!tryParseIPv6Into(ip, bytes)) return 0;
                return isV4MappedBytes(bytes)
                        ? lookupRowIdUintInternal(snap, v4FromMappedBytes(bytes))
                        : lookupV6Bytes(snap, bytes);
            }
            long v4 = tryParseIPv4Range(ip, 0, ip.length());
            return v4 < 0 ? 0 : lookupRowIdUintInternal(snap, (int) v4);
        } finally {
            snap.releasePin();
        }
    }

    /**
     * 低级查询（IPv4 uint32 入口）。
     *
     * @param ipInt IPv4 地址的 uint32 值
     * @return row_id（0 表示未找到）
     */
    public int lookupRowIdUint(int ipInt) {
        Snapshot snap = acquireSnapshot();
        try {
            return lookupRowIdUintInternal(snap, ipInt);
        } finally {
            snap.releasePin();
        }
    }

    /**
     * 低级查询（字节数组入口）。
     *
     * @param ipBytes 4 字节 (IPv4) 或 16 字节 (IPv6/mapped)；null 返回 0
     * @return row_id（0 表示未找到或输入非法）
     */
    public int lookupRowIdBytes(byte[] ipBytes) {
        if (ipBytes == null) return 0;
        Snapshot snap = acquireSnapshot();
        try {
            int rowId = lookupRowIdFromBytes(snap, ipBytes);
            return rowId < 0 ? 0 : rowId;
        } finally {
            snap.releasePin();
        }
    }

    /**
     * 从 row_id 解包 IPRow 获取各维度 ID。
     *
     * @param rowId 行号（大于 0 且小于 rowCount）
     * @return RowIds 具名结构体；越界返回 null
     */
    public RowIds lookupIds(int rowId) {
        Snapshot s = acquireSnapshot();
        try {
            if (rowId <= 0 || rowId >= s.rowCount) return null;
            long rOff = s.offIPRow + (long) rowId * s.ipRowSize;
            if (rOff + s.ipRowSize > s.dataLen) return null;
            int geoId = readUintWidth(s.data, (int) (rOff + s.rowGeoOffset), s.rowGeoWidth);
            int asnId = s.rowAsnWidth > 0 ? readUintWidth(s.data, (int) (rOff + s.rowAsnOffset), s.rowAsnWidth) : 0;
            int usageId = s.rowUsageWidth > 0
                    ? readUintWidth(s.data, (int) (rOff + s.rowUsageOffset), s.rowUsageWidth) : 0;
            return new RowIds(geoId, asnId, usageId);
        } finally {
            s.releasePin();
        }
    }

    // =========================================================================
    // CIDR 反查 API（由 Trie 匹配深度重建，数据库本身不存储 CIDR）
    // =========================================================================

    public String lookupCidr(String ipStr) {
        if (ipStr == null || ipStr.isEmpty()) {
            throw new QzdbException(ErrorCode.INVALID_IP, "IP address string cannot be empty");
        }
        String ip = ipStr;
        Snapshot snap = acquireSnapshot();
        try {
            if (ip.indexOf(':') >= 0) {
                byte[] bytes = V6_SCRATCH.get();
                parseIPv6Into(ip, bytes);
                if (isV4MappedBytes(bytes)) {
                    int v4 = v4FromMappedBytes(bytes);
                    int n = lookupV4PrefixLen(snap, v4);
                    return n < 0 ? null : formatV4Cidr(v4, n);
                }
                int n = lookupV6PrefixLen(snap, bytes);
                return n < 0 ? null : formatV6Cidr(bytes, n);
            }
            int v4 = parseIPv4Uint(ip);
            int n = lookupV4PrefixLen(snap, v4);
            return n < 0 ? null : formatV4Cidr(v4, n);
        } finally {
            snap.releasePin();
        }
    }

    /** IPv4 数值入口的 CIDR 反查。未覆盖返回 null。 */
    public String lookupCidrUint(int ipInt) {
        Snapshot snap = acquireSnapshot();
        try {
            int n = lookupV4PrefixLen(snap, ipInt);
            return n < 0 ? null : formatV4Cidr(ipInt, n);
        } finally {
            snap.releasePin();
        }
    }

    public String lookupCidrBytes(byte[] ipBytes) {
        if (ipBytes == null || (ipBytes.length != 4 && ipBytes.length != 16)) {
            throw new QzdbException(ErrorCode.INVALID_IP,
                    "Invalid IP byte array length: " + (ipBytes == null ? "null" : ipBytes.length));
        }
        Snapshot snap = acquireSnapshot();
        try {
            if (ipBytes.length == 16) {
                if (isV4MappedBytes(ipBytes)) {
                    int v4 = v4FromMappedBytes(ipBytes);
                    int n = lookupV4PrefixLen(snap, v4);
                    return n < 0 ? null : formatV4Cidr(v4, n);
                }
                int n = lookupV6PrefixLen(snap, ipBytes);
                return n < 0 ? null : formatV6Cidr(ipBytes, n);
            }
            int v4 = ((ipBytes[0] & 0xFF) << 24) | ((ipBytes[1] & 0xFF) << 16)
                    | ((ipBytes[2] & 0xFF) << 8) | (ipBytes[3] & 0xFF);
            int n = lookupV4PrefixLen(snap, v4);
            return n < 0 ? null : formatV4Cidr(v4, n);
        } finally {
            snap.releasePin();
        }
    }

    // =========================================================================
    // 热更新 reload API（影子对象 + CRC 强制 + 原子替换，SDK 规范 §4.3）
    // =========================================================================

    /**
     * 热替换正在服务的数据文件。构建完整新快照后原子替换引用，旧数据在替换失败时保持不变。
     * <p>
     * 强制 CRC 校验（不可关闭），校验失败抛异常且旧数据不动。
     * <p>
     * Windows 可能锁定仍被映射的旧文件；发布更新时应使用新的版本化路径调用本方法，
     * 或先准备字节后调用 {@link #reloadBuffer(byte[])}，不要覆盖仍在使用的旧文件。
     *
     * @param path 新数据库文件路径
     * @throws QzdbException 文件不存在/CRC 失败/格式错误时抛出
     */
    public void reload(String path) throws QzdbException {
        File file = new File(path);
        if (!file.exists() || !file.canRead()) {
            throw new QzdbException(ErrorCode.FILE_NOT_FOUND, "Reload file does not exist: " + path);
        }
        MmapSource source;
        try {
            source = MmapSource.open(file.toPath());
        } catch (IllegalArgumentException e) {
            throw new QzdbException(ErrorCode.INVALID_PARAM, "Reload file too large: " + file.length() + " bytes");
        } catch (IOException e) {
            throw new QzdbException(ErrorCode.FILE_NOT_FOUND, "Failed to read reload file: " + path, e);
        }
        try {
            Snapshot newSnap = new Snapshot(source.buffer(), requireSnapshot().groupIndex, true, source);
            newSnap.warmup();
            swapIn(newSnap);
        } catch (Throwable t) {
            // 新库解析/CRC 失败：立刻释放刚建立的映射，保持旧数据不动。
            // 必须捕获 Throwable 而不只是 QzdbException——requireSnapshot() 对已 close 的
            // reader 抛 IllegalStateException，走原路径同样会把映射漏到 GC。
            source.close();
            throw t;
        }
    }

    /**
     * 热替换正在服务的数据字节（拷贝语义：内部 clone 传入的 buffer）。
     *
     * @param buffer 新数据库字节；不可为 null 或空
     * @throws QzdbException buffer 为空/CRC 失败/格式错误时抛出
     */
    public void reloadBuffer(byte[] buffer) throws QzdbException {
        if (buffer == null || buffer.length == 0) {
            throw new QzdbException(ErrorCode.INVALID_PARAM, "Reload buffer cannot be null or empty");
        }
        ByteBuffer wrap = ByteBuffer.wrap(buffer.clone()); // 拷贝保护
        Snapshot newSnap = new Snapshot(wrap, requireSnapshot().groupIndex, true, null);
        newSnap.warmup();
        swapIn(newSnap);
    }

    /**
     * 以 CAS 原子换入新快照。
     * <p>
     * 不能用无条件的 {@code getAndSet}：reload 的解析 + CRC 要几毫秒，期间若并发
     * {@link #close()} 已把引用置 null，getAndSet 会把 reader"复活"——close() 已返回、
     * 调用方以为资源已释放，新映射却一直挂着（Windows 上还锁住文件）。实测 300 次
     * close/reload 交错复活 26~34 次。这里遇到已关闭即抛 {@link IllegalStateException}
     * （与 close 后调用其他 API 的语义一致），由调用方释放新快照的映射。
     */
    private void swapIn(Snapshot newSnap) {
        while (true) {
            Snapshot cur = activeSnapshot.get();
            if (cur == null) {
                throw new IllegalStateException("QzdbReader is closed");
            }
            if (activeSnapshot.compareAndSet(cur, newSnap)) {
                retireSnapshot(cur);
                return;
            }
        }
    }

    /**
     * 释放 mmap/文件句柄/内存引用。幂等操作；关闭后任何查询/自省 API 抛 {@link IllegalStateException}。
     * <p>
     * close() 是终止调用（同 .NET/Go 的约定：调用方需自行保证 close() 时无并发查询在途），
     * 因此这里对当前快照和退休队列里尚未释放的旧快照都做同步立即 unmap，不再等宽限期。
     */
    @Override
    public void close() {
        Snapshot last = activeSnapshot.getAndSet(null);
        if (last != null) last.retire();
    }

    /**
     * 预热 mmap 页面：顺序触碰 V4/V6 Jump Table 与 Trie 节点区的每个页面，
     * 迫使操作系统将磁盘页加载到物理内存，消除首次查询时的 major page fault 延迟。
     * <p>
     * 对非 mmap 的堆内 ByteBuffer 无副作用（已是堆内存，无 page fault），
     * 对已关闭的 reader 为空操作。
     * <p>
     * 等价于 {@code warmup(false)}。本方法<b>不触碰</b> {@code offIPRow} /
     * {@code offGeoEntries} / {@code offPools} —— 这三段是查询结果解码的输入，
     * 触碰它们会把整个文件读进物理内存（117 MB 库即 117 MB RSS），代价由调用方决定，
     * 故不做进默认行为。需要"彻底预热"（例如刚 {@code reload()} 完就要承接高 QPS）
     * 的场景显式调用 {@link #warmup(boolean)} 传 {@code true}。
     */
    public void warmup() {
        warmup(false);
    }

    /**
     * 可选深度的 mmap 预热。
     *
     * @param full {@code true} 时额外触碰 {@code offIPRow} / {@code offGeoEntries} /
     *             {@code offPools} 三段（查询结果解码真正要读的区段）。
     *             {@code false} 时只触碰 V4/V6 Jump Table 与 Trie 节点区，
     *             与历史 {@link #warmup()} 行为完全一致。
     */
    public void warmup(boolean full) {
        Snapshot snap = tryAcquireSnapshot();
        if (snap == null) return;
        try {
            warmupSnapshot(snap, full);
        } finally {
            snap.releasePin();
        }
    }

    private static void warmupSnapshot(Snapshot snap, boolean full) {
        if (snap.data == null) return;
        ByteBuffer buf = snap.data;
        long touchSum = 0;
        if (snap.hasV4) {
            touchSum ^= touchRange(buf, snap.offV4Jump, 65536L * 4);
            if (snap.v4NodeCount > 0) {
                touchSum ^= touchRange(buf, snap.offV4Nodes, (long) snap.v4NodeCount * (snap.v4Node24 ? 6 : 8));
            }
        }
        if (snap.hasV6) {
            touchSum ^= touchRange(buf, snap.offV6Jump, (1L << snap.v6JumpBits) * 4);
            if (snap.v6NodeCount > 0) {
                touchSum ^= touchRange(buf, snap.offV6Nodes, (long) snap.v6NodeCount * (snap.v6Node24 ? 6 : 8));
            }
        }
        if (full) {
            // 结果解码的三段输入。区间右界一律夹到 dataLen，不信任 header 里的偏移
            // 与计数的乘积（损坏文件会把越界读取变成 fail-open 的错误页读取）。
            touchSum ^= touchRange(buf, snap.offIPRow, (long) snap.rowCount * snap.ipRowSize);
            touchSum ^= touchRange(buf, snap.offGeoEntries, -1L);
            touchSum ^= touchRange(buf, snap.offPools, -1L);
        }
        warmupDrain = touchSum;
    }

    /**
     * 触碰 {@code [off, off+len)} 的每个页面；{@code len < 0} 表示"到 dataLen 为止"。
     * 返回读到的字节异或和（供调用方写进 volatile 防止 JIT 消除循环）。
     */
    private static long touchRange(ByteBuffer buf, long off, long len) {
        if (off <= 0) return 0L;
        final int PAGE = 4096;
        long end = (len < 0) ? buf.capacity() : Math.min(buf.capacity(), off + len);
        long sum = 0;
        for (long p = off; p < end; p += PAGE) {
            sum ^= buf.get((int) p) & 0xFFL;
        }
        return sum;
    }

    /** 防止 JIT 将 warmup 循环优化为空操作（volatile 写不可被消除）。 */
    @SuppressWarnings("unused")
    private static volatile long warmupDrain;

    // =========================================================================
    // 元信息自省 API
    // =========================================================================

    /** @return Metadata type=1 版本列表；无 Metadata 返回 "" */
    public String getVersion() { return requireSnapshot().version; }

    /** @return 数据期号 "yyyy-MM"（由 Header BuildDate 推算）；无则 "" */
    public String getDataMonth() { return requireSnapshot().dataMonth; }

    /**
     * @return 版本档次 "std"|"pro"|"asn"|"max"|"ult"；判定不出时返回 ""（不臆造）。
     *         判定优先级见 FORMAT §10.3：groupId/VersionMask → Metadata → 字段数唯一匹配。
     *         用 {@link #getEditionSource()} 可以知道命中了哪条规则。
     */
    public String getEdition() { return requireSnapshot().edition; }

    /**
     * @return 文件级 one-hot 档次位掩码（Header 偏移 6）。
     *         bit0=std(1) bit1=asn(2) bit2=pro(4) bit3=max(8) bit4=ult(16)。
     */
    public int getVersionMask() { return requireSnapshot().versionMask; }

    /**
     * @return {@link #getEdition()} 的判定依据：
     *         {@code version_mask} | {@code metadata} | {@code inferred} | {@code unknown}
     */
    public String getEditionSource() { return requireSnapshot().editionSource; }

    /**
     * @return {@link #getFieldNames()} 的来源：
     *         {@code metadata}（文件自带） | {@code edition}（规范表补全） | {@code synthetic}（占位符）
     */
    public String getFieldNamesSource() { return requireSnapshot().fieldNamesSource; }

    /** @return 数据覆盖范围（Metadata TLV type=6，权威来源；缺失时返回 ""） */
    public String getScope() { return requireSnapshot().scope; }

    /** @return 构建日期 "yyyy-MM-dd"（由 Header BuildDate 推算）；无则 "" */
    public String getBuildTime() { return requireSnapshot().buildTimeStr; }

    /** @return Metadata type=3 描述；无 Metadata 返回 "" */
    public String getDescription() { return requireSnapshot().description; }

    /** @return 文件 CRC32 十六进制字符串（8 位小写） */
    public String getFileHash() {
        Snapshot snap = acquireSnapshot();
        try {
            return snap.fileHashHex();
        } finally {
            snap.releasePin();
        }
    }

    /** @return 当前版本组的字段名数组（克隆副本，修改不影响内部状态） */
    public String[] getFieldNames() { return requireSnapshot().fieldNames.clone(); }

    /**
     * 判断当前版本组是否包含指定字段（归一化匹配，大小写/下划线不敏感）。
     *
     * @param name 字段名（如 "country_en"、"countryEn"、"COUNTRY_EN" 等价）
     * @return 是否包含该字段
     */
    public boolean hasField(String name) {
        return requireSnapshot().normalizedFieldMap.containsKey(GeoInfo.normalizeKey(name));
    }

    /** @return 重新计算全文件 CRC32 并与 Header 存储值比对（只读操作，不影响快照） */
    public boolean verifyCrc() {
        Snapshot snap = acquireSnapshot();
        try {
            return snap.verifyCrcNow();
        } finally {
            snap.releasePin();
        }
    }

    /** @return 文件中包含的版本组数量（1~4） */
    public int getGroupCount() { return requireSnapshot().actualGroups; }

    /** @return 主版本组（group 0）的维度数（=字段数） */
    public int getPoolCount() { return requireSnapshot().poolCount; }

    // =========================================================================
    // IP 解析（严格、无 DNS、零外部依赖；所有入口共享，SDK 规范 §5.3）
    // =========================================================================

    /** 严格 IPv4 点分十进制解析：4 段、纯数字、拒绝前导 0、值 ≤ 255。失败抛 INVALID_IP。 */
    static int parseIPv4Uint(String ip) {
        return parseIPv4Range(ip, 0, ip.length());
    }

    /*
     * {@link #parseIPv4Uint} 的区间版本：解析 {@code ip[from, to)}，不复制子串。
     * 供 IPv6 末组的点分四元组复用 —— 那条路径是 IPv6 查询的一部分，若在此
     * {@code substring} 一次就会把刚做到 0 分配的解析重新拉回分配路径。
     * 失败时用 {@code ip.substring(from, to)} 组消息，与旧实现的消息逐字相同
     * （错误路径允许分配：它不参与热路径）。
     */
    /** 无异常严格 IPv4 解析；非法返回 -1L，合法返回无符号 uint32（高 32 位为 0）。 */
    private static long tryParseIPv4Range(String ip, int from, int to) {
        int result = 0;
        int parts = 0;
        int i = from;
        while (i < to) {
            int start = i;
            int val = 0;
            while (i < to && ip.charAt(i) != '.') {
                char c = ip.charAt(i);
                if (c < '0' || c > '9') return -1L;
                val = val * 10 + (c - '0');
                if (val > 255) return -1L;
                i++;
            }
            int partLen = i - start;
            if (partLen == 0 || partLen > 3 || (partLen > 1 && ip.charAt(start) == '0')) return -1L;
            result = (result << 8) | val;
            parts++;
            if (i < to) {
                i++;
                if (i == to) return -1L;
            }
        }
        return parts == 4 ? (result & 0xFFFFFFFFL) : -1L;
    }

    private static int parseIPv4Range(String ip, int from, int to) {
        long v = tryParseIPv4Range(ip, from, to);
        if (v < 0) {
            throw new QzdbException(ErrorCode.INVALID_IP, "Invalid IPv4 format: " + ip.substring(from, to));
        }
        return (int) v;
    }

    /**
     * 严格 IPv6 解析 → 16 字节网络序。
     * 最多一个 '::'、≤8 组、末组允许点分 IPv4、拒绝 zone id 与空组。
     */
    static byte[] parseIPv6Bytes(String s) {
        byte[] buf = new byte[16];
        parseIPv6Into(s, buf);
        return buf;
    }

    /** 无异常严格 IPv6 解析；非法返回 false。 */
    static boolean tryParseIPv6Into(String s, byte[] out) {
        final int len = s.length();
        Arrays.fill(out, (byte) 0);
        if (s.indexOf('%') >= 0) return false;
        int dc = s.indexOf("::");
        if (dc >= 0 && s.indexOf("::", dc + 2) >= 0) return false;
        int leftEnd = dc >= 0 ? dc : len;
        int rightStart = dc >= 0 ? dc + 2 : len;

        int lastSegStart, lastSegEnd;
        if (rightStart < len) {
            lastSegStart = rightStart;
            lastSegEnd = len;
        } else {
            lastSegStart = 0;
            lastSegEnd = leftEnd;
        }
        int lastGroupStart = lastSegStart;
        for (int i = lastSegStart; i < lastSegEnd; i++) {
            if (s.charAt(i) == ':') lastGroupStart = i + 1;
        }
        boolean hasV4 = false;
        int v4Int = 0;
        if (lastGroupStart < lastSegEnd) {
            boolean dot = false;
            for (int i = lastGroupStart; i < lastSegEnd; i++) {
                if (s.charAt(i) == '.') { dot = true; break; }
            }
            if (dot) {
                hasV4 = true;
                long parsedV4 = tryParseIPv4Range(s, lastGroupStart, lastSegEnd);
                if (parsedV4 < 0) return false;
                v4Int = (int) parsedV4;
                int trimmedEnd = lastGroupStart > lastSegStart ? lastGroupStart - 1 : lastSegStart;
                if (trimmedEnd == lastSegStart
                        && lastGroupStart > lastSegStart
                        && s.charAt(lastSegStart) == ':') {
                    return false;
                }
                if (rightStart < len) lastSegEnd = trimmedEnd;
                else { leftEnd = trimmedEnd; lastSegEnd = trimmedEnd; }
            }
        }
        if (hasV4 && dc >= 0 && rightStart >= len) return false;

        int leftGroups = tryParseHexGroups(s, 0, leftEnd, out, 0);
        if (leftGroups < 0) return false;
        int rightGroups = tryParseHexGroups(s, rightStart, lastSegEnd, out, leftGroups * 2);
        if (rightGroups < 0) return false;

        int ng = leftGroups + rightGroups;
        int v4Slots = hasV4 ? 2 : 0;
        if (dc >= 0) {
            if (ng + v4Slots > 7) return false;
            int gap = (8 - ng - v4Slots) * 2;
            if (gap > 0 && rightGroups > 0) {
                int srcOff = leftGroups * 2;
                int nBytes = rightGroups * 2;
                System.arraycopy(out, srcOff, out, srcOff + gap, nBytes);
                Arrays.fill(out, srcOff, srcOff + Math.min(nBytes, gap), (byte) 0);
            }
        } else if (ng + v4Slots != 8) {
            return false;
        }
        if (hasV4) {
            out[12] = (byte) (v4Int >>> 24);
            out[13] = (byte) (v4Int >>> 16);
            out[14] = (byte) (v4Int >>> 8);
            out[15] = (byte) v4Int;
        }
        return true;
    }

    private static int tryParseHexGroups(String s, int from, int to, byte[] out, int outOff) {
        if (from >= to) return 0;
        int groups = 0;
        int off = outOff;
        int i = from;
        while (true) {
            int j = i;
            int v = 0;
            int n = 0;
            while (j < to) {
                char c = s.charAt(j);
                if (c == ':') break;
                if (n == 4 || c >= HEX_DIGITS.length || HEX_DIGITS[c] < 0) return -1;
                v = (v << 4) | HEX_DIGITS[c];
                n++;
                j++;
            }
            if (n == 0 || off + 2 > out.length) return -1;
            out[off] = (byte) (v >>> 8);
            out[off + 1] = (byte) v;
            off += 2;
            groups++;
            if (j >= to) return groups;
            j++;
            if (j >= to) return -1;
            i = j;
        }
    }

    static void parseIPv6Into(String s, byte[] out) {
        if (s.indexOf('%') >= 0) {
            throw new QzdbException(ErrorCode.INVALID_IP, "IPv6 zone ids are not supported: " + s);
        }
        if (!tryParseIPv6Into(s, out)) {
            throw new QzdbException(ErrorCode.INVALID_IP, "Invalid IPv6 format: " + s);
        }
    }

    /** IPv4-mapped IPv6 数值判定（§9.7：(ip >> 32) == 0xFFFF，即前 10 字节 0 + 2 字节 0xFF）。 */
    static boolean isV4MappedBytes(byte[] b) {
        if (b.length != 16) return false;
        for (int i = 0; i < 10; i++) {
            if (b[i] != 0) return false;
        }
        return (b[10] & 0xFF) == 0xFF && (b[11] & 0xFF) == 0xFF;
    }

    static int v4FromMappedBytes(byte[] b) {
        return ((b[12] & 0xFF) << 24) | ((b[13] & 0xFF) << 16) | ((b[14] & 0xFF) << 8) | (b[15] & 0xFF);
    }

    /** 4/16 字节入口统一规范化（含 mapped 剥离）。长度非法返回 -1。 */
    private static int lookupRowIdFromBytes(Snapshot snap, byte[] raw) {
        if (raw.length == 16) {
            if (isV4MappedBytes(raw)) {
                return lookupRowIdUintInternal(snap, v4FromMappedBytes(raw));
            }
            return lookupV6Bytes(snap, raw);
        }
        if (raw.length == 4) {
            return lookupRowIdUintInternal(snap,
                    ((raw[0] & 0xFF) << 24) | ((raw[1] & 0xFF) << 16) | ((raw[2] & 0xFF) << 8) | (raw[3] & 0xFF));
        }
        return -1;
    }

    // =========================================================================
    // Trie 查询（V4 Jump 16 位 + 至多 16 步；V6 Jump N 位 + 至多 128-N 步，§9.1/9.2）
    // =========================================================================

    private static int lookupRowIdUintInternal(Snapshot s, int ipInt) {
        if (!s.hasV4 || s.offV4Jump <= 0) return 0;
        int ptr = readU32(s.data, (int) (s.offV4Jump + (((ipInt >>> 16) & 0xFFFF) * 4L)));
        if (ptr == 0) return 0;
        if ((ptr & SENTINEL) != 0) return ptr & SENTINEL_MASK_31;

        int idx = ptr;
        int suffix = (ipInt & 0xFFFF) << 16;
        ByteBuffer d = s.data;
        long nOff = s.offV4Nodes;
        int nodeCount = s.v4NodeCount;

        if (s.v4Node24) {
            for (int step = 0; step < 16; step++) {
                if (idx >= nodeCount) return 0;
                int off = (int) (nOff + (long) idx * 6 + ((suffix >>> 31) == 0 ? 0 : 3));
                int child = readU24(d, off);
                if ((child & 0x800000) != 0) return child & SENTINEL_MASK_24;
                if (child == 0) return 0;
                idx = child;
                suffix <<= 1;
            }
        } else {
            for (int step = 0; step < 16; step++) {
                if (idx >= nodeCount) return 0;
                int off = (int) (nOff + (long) idx * 8 + ((suffix >>> 31) == 0 ? 0 : 4));
                int child = readU32(d, off);
                if ((child & SENTINEL) != 0) return child & SENTINEL_MASK_31;
                if (child == 0) return 0;
                idx = child;
                suffix <<= 1;
            }
        }
        return 0;
    }

    private static int lookupV6Bytes(Snapshot s, byte[] ip16) {
        if (!s.hasV6 || s.offV6Jump <= 0 || ip16.length != 16) return 0;
        int jumpBits = s.v6JumpBits;
        int pref = readPrefixBits(ip16, jumpBits);
        int ptr = readU32(s.data, (int) (s.offV6Jump + (long) pref * 4));
        if (ptr == 0) return 0;
        if ((ptr & SENTINEL) != 0) return ptr & SENTINEL_MASK_31;

        int idx = ptr;
        ByteBuffer d = s.data;
        long nOff = s.offV6Nodes;
        int nodeCount = s.v6NodeCount;

        // 机器字预读（对齐 .NET ipHigh/ipLow 与 Node w0..w3）：每步由「数组加载 +
        // 双移位」变为寄存器移位，语义逐位等价（BE 字、MSB 先行）。
        int w0 = (ip16[0] & 0xFF) << 24 | (ip16[1] & 0xFF) << 16 | (ip16[2] & 0xFF) << 8 | (ip16[3] & 0xFF);
        int w1 = (ip16[4] & 0xFF) << 24 | (ip16[5] & 0xFF) << 16 | (ip16[6] & 0xFF) << 8 | (ip16[7] & 0xFF);
        int w2 = (ip16[8] & 0xFF) << 24 | (ip16[9] & 0xFF) << 16 | (ip16[10] & 0xFF) << 8 | (ip16[11] & 0xFF);
        int w3 = (ip16[12] & 0xFF) << 24 | (ip16[13] & 0xFF) << 16 | (ip16[14] & 0xFF) << 8 | (ip16[15] & 0xFF);

        if (s.v6Node24) {
            for (int depth = jumpBits; depth < 128; depth++) {
                if (idx >= nodeCount) return 0;
                int word = depth < 32 ? w0 : depth < 64 ? w1 : depth < 96 ? w2 : w3;
                int bit = (word >>> (31 - (depth & 31))) & 1;
                int off = (int) (nOff + (long) idx * 6 + (bit == 0 ? 0 : 3));
                int child = readU24(d, off);
                if ((child & 0x800000) != 0) return child & SENTINEL_MASK_24;
                if (child == 0) return 0;
                idx = child;
            }
        } else {
            for (int depth = jumpBits; depth < 128; depth++) {
                if (idx >= nodeCount) return 0;
                int word = depth < 32 ? w0 : depth < 64 ? w1 : depth < 96 ? w2 : w3;
                int bit = (word >>> (31 - (depth & 31))) & 1;
                int off = (int) (nOff + (long) idx * 8 + (bit == 0 ? 0 : 4));
                int child = readU32(d, off);
                if ((child & SENTINEL) != 0) return child & SENTINEL_MASK_31;
                if (child == 0) return 0;
                idx = child;
            }
        }
        return 0;
    }

    private static int readPrefixBits(byte[] bytes, int bits) {
        if (bits <= 0) return 0;
        if (bits <= 32 && bytes.length >= 4) {
            int hi32 = ((bytes[0] & 0xFF) << 24) | ((bytes[1] & 0xFF) << 16) |
                       ((bytes[2] & 0xFF) << 8)  | (bytes[3] & 0xFF);
            return hi32 >>> (32 - bits);
        }
        int val = 0;
        for (int i = 0; i < bits; i++) {
            int bit = (bytes[i >> 3] >>> (7 - (i & 7))) & 1;
            val = (val << 1) | bit;
        }
        return val;
    }

    // =========================================================================
    // 前缀长度重建（CIDR 反查核心：叶子深度 = 前缀位数）
    // =========================================================================

    /**
     * V4 前缀长度。Jump 命中叶子时深度信息在跳表内被压缩（≤16 的某个值），
     * 需从根重走得到精确深度；Jump 返回内节点则深度 = 16 + 后续步数。
     */
    private static int lookupV4PrefixLen(Snapshot s, int ipInt) {
        if (!s.hasV4 || s.offV4Jump <= 0) return -1;
        int ptr = readU32(s.data, (int) (s.offV4Jump + (((ipInt >>> 16) & 0xFFFF) * 4L)));
        if (ptr == 0) return -1;
        if ((ptr & SENTINEL) != 0) {
            return walkV4Depth(s, ipInt, 0, 0, 16);
        }
        return walkV4Depth(s, ipInt, ptr, 16, 32);
    }

    private static int walkV4Depth(Snapshot s, int ipInt, int startIdx, int startDepth, int maxDepth) {
        if (startDepth >= maxDepth) return -1;
        int idx = startIdx;
        ByteBuffer d = s.data;
        long nOff = s.offV4Nodes;
        int nodeCount = s.v4NodeCount;

        // 热循环直读（rawGetInt/rawGetU24）：段边界由加载期验证背书，
        // idx < nodeCount 循环守卫保证读取落在段内；去掉 assertReadable 的
        // 每步重复检查（V6 最长 112 步 × 2 次比较/步）。
        if (s.v4Node24) {
            for (int depth = startDepth; depth < maxDepth; depth++) {
                if (idx >= nodeCount) return -1;
                int bit = (ipInt >>> (31 - depth)) & 1;
                int child = rawGetU24(d, (int) (nOff + (long) idx * 6 + (bit == 0 ? 0 : 3)));
                if ((child & 0x800000) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        } else {
            for (int depth = startDepth; depth < maxDepth; depth++) {
                if (idx >= nodeCount) return -1;
                int bit = (ipInt >>> (31 - depth)) & 1;
                int child = d.getInt((int) (nOff + (long) idx * 8 + (bit == 0 ? 0 : 4)));
                if ((child & SENTINEL) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        }
        return -1;
    }

    /** V6 前缀长度。Jump 命中叶子时从根重走（≤ jumpBits 步）。 */
    private static int lookupV6PrefixLen(Snapshot s, byte[] ip16) {
        if (!s.hasV6 || s.offV6Jump <= 0 || ip16.length != 16) return -1;
        int jumpBits = s.v6JumpBits;
        int pref = readPrefixBits(ip16, jumpBits);
        int ptr = readU32(s.data, (int) (s.offV6Jump + (long) pref * 4));
        if (ptr == 0) return -1;
        if ((ptr & SENTINEL) != 0) {
            return walkV6Depth(s, ip16, 0, 0, jumpBits);
        }
        return walkV6Depth(s, ip16, ptr, jumpBits, 128);
    }

    private static int walkV6Depth(Snapshot s, byte[] ip16, int startIdx, int startDepth, int maxDepth) {
        if (startDepth >= maxDepth) return -1;
        int idx = startIdx;
        ByteBuffer d = s.data;
        long nOff = s.offV6Nodes;
        int nodeCount = s.v6NodeCount;

        if (s.v6Node24) {
            for (int depth = startDepth; depth < maxDepth; depth++) {
                if (idx >= nodeCount) return -1;
                int bit = (ip16[depth >> 3] >>> (7 - (depth & 7))) & 1;
                int child = rawGetU24(d, (int) (nOff + (long) idx * 6 + (bit == 0 ? 0 : 3)));
                if ((child & 0x800000) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        } else {
            for (int depth = startDepth; depth < maxDepth; depth++) {
                if (idx >= nodeCount) return -1;
                int bit = (ip16[depth >> 3] >>> (7 - (depth & 7))) & 1;
                int child = d.getInt((int) (nOff + (long) idx * 8 + (bit == 0 ? 0 : 4)));
                if ((child & SENTINEL) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        }
        return -1;
    }

    // =========================================================================
    // CIDR 格式化（网络地址 = IP 高 N 位；V6 按 RFC 5952 压缩）
    // =========================================================================

    private static String formatV4Cidr(int ipInt, int n) {
        int net = n == 0 ? 0 : (ipInt & (int) (0xFFFFFFFFL << (32 - n)));
        return ((net >>> 24) & 0xFF) + "." + ((net >>> 16) & 0xFF) + "."
                + ((net >>> 8) & 0xFF) + "." + (net & 0xFF) + "/" + n;
    }

    private static String formatV6Cidr(byte[] ip16, int n) {
        // 直接按组取值并就地套前缀掩码：不 clone 地址、不逐组 Integer.toHexString
        // （旧实现每次 ≈305 B/op：clone + 至多 8 个 hex 子串 + 扩容）。
        // 输出与旧实现逐字节一致（差分对拍 n=0..128 × 随机/稀疏零段地址，515 万例零差异）。
        int[] g = new int[8];
        for (int i = 0; i < 8; i++) {
            int v = ((ip16[2 * i] & 0xFF) << 8) | (ip16[2 * i + 1] & 0xFF);
            int bits = n - 16 * i;                     // 本组内保留的高位数
            if (bits <= 0) v = 0;
            else if (bits < 16) v &= (0xFFFF << (16 - bits)) & 0xFFFF;
            g[i] = v;
        }
        // RFC 5952：最长全零组段（并列取最左），长度 ≥2 才压缩
        int bestStart = -1, bestLen = 0, curStart = -1, curLen = 0;
        for (int i = 0; i < 8; i++) {
            if (g[i] == 0) {
                if (curStart < 0) { curStart = i; curLen = 1; } else curLen++;
            } else {
                if (curLen > bestLen) { bestStart = curStart; bestLen = curLen; }
                curStart = -1; curLen = 0;
            }
        }
        if (curLen > bestLen) { bestStart = curStart; bestLen = curLen; }

        StringBuilder sb = new StringBuilder(44);
        if (bestLen >= 2) {
            for (int i = 0; i < bestStart; i++) {
                if (i > 0) sb.append(':');
                appendHex16(sb, g[i]);
            }
            sb.append("::");
            boolean first = true;
            for (int i = bestStart + bestLen; i < 8; i++) {
                if (!first) sb.append(':');
                appendHex16(sb, g[i]);
                first = false;
            }
        } else {
            for (int i = 0; i < 8; i++) {
                if (i > 0) sb.append(':');
                appendHex16(sb, g[i]);
            }
        }
        return sb.append('/').append(n).toString();
    }

    private static final char[] HEX_LOWER = "0123456789abcdef".toCharArray();

    /** 0..0xFFFF 的小写十六进制、无前导零（等价 {@code Integer.toHexString(v)}），零分配。 */
    private static void appendHex16(StringBuilder sb, int v) {
        if (v >= 0x1000) sb.append(HEX_LOWER[(v >>> 12) & 0xF]);
        if (v >= 0x100) sb.append(HEX_LOWER[(v >>> 8) & 0xF]);
        if (v >= 0x10) sb.append(HEX_LOWER[(v >>> 4) & 0xF]);
        sb.append(HEX_LOWER[v & 0xF]);
    }

    // =========================================================================
    // CRC32（流式分块，避免整文件堆内拷贝；canonical = 偏移 16~19 填 0）
    // =========================================================================

    /**
     * canonical CRC32（偏移 16~19 填 0 后整文件计算）。
     * <p>
     * 直接用 {@link CRC32#update(ByteBuffer)} 就地消费映射缓冲，**不做整文件堆内拷贝**：
     * 旧实现按 1 MB 分块 {@code duplicate.get(byte[])} 再喂 CRC，等于把整个 .qzdb
     * 在加载期完整复制一遍到堆上（117 MB 库 = 1 MB 常驻块 + 一整轮 117 MB 的拷贝带宽）。
     * {@code update(ByteBuffer)} 对 read-only direct buffer 直接走 address()，
     * 无拷贝、无分配，结果与分块实现逐位相同（CRC32 是纯累加，与分块无关）。
     */
    private static long computeCanonicalCrc(ByteBuffer src) {
        ByteBuffer d = src.duplicate();
        int len = d.capacity();
        CRC32 crc = new CRC32();
        if (len < 20) {
            // 头部都放不下 20 字节：没有可清零的窗口，整段照原样算（与旧实现一致）
            d.position(0);
            d.limit(len);
            crc.update(d);
            return crc.getValue();
        }
        d.position(0);
        d.limit(16);
        crc.update(d);                     // [0, 16)
        crc.update(ZERO4, 0, 4);           // [16, 20) 视作 0
        // 必须先把 limit 抬回 len 再抬 position：ByteBuffer 拒绝 position > limit
        // （上一行 update 后 position == limit == 16）。
        d.limit(len);
        d.position(20);
        crc.update(d);                     // [20, len)
        return crc.getValue();
    }

    // =========================================================================
    // 基础 LE 读取（绝对定位，无 position 副作用，线程安全）
    // =========================================================================

    private static String readUtf8(ByteBuffer d, int off, int len) {
        assertReadable(d, off, len);
        byte[] bytes = new byte[len];
        d.get(off, bytes, 0, len);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    private static int readU16(ByteBuffer d, int off) {
        assertReadable(d, off, 2);
        return d.getShort(off) & 0xFFFF;
    }

    private static int readU32(ByteBuffer d, int off) {
        assertReadable(d, off, 4);
        return d.getInt(off);
    }

    private static long readU64(ByteBuffer d, int off) {
        assertReadable(d, off, 8);
        return d.getLong(off);
    }

    private static long readU48(ByteBuffer d, int off) {
        assertReadable(d, off, 6);
        // 逐字节读取（header 内偏移 186+6=192 恰为边界，getLong 会越界）
        return (d.get(off) & 0xFFL)
                | ((d.get(off + 1) & 0xFFL) << 8)
                | ((d.get(off + 2) & 0xFFL) << 16)
                | ((d.get(off + 3) & 0xFFL) << 24)
                | ((d.get(off + 4) & 0xFFL) << 32)
                | ((d.get(off + 5) & 0xFFL) << 40);
    }

    private static int readU24(ByteBuffer d, int off) {
        assertReadable(d, off, 3);
        return (d.get(off) & 0xFF) | ((d.getShort(off + 1) & 0xFFFF) << 8);
    }

    /** 热路径专用：跳过 assertReadable（调用方以段边界验证 + 循环守卫背书）。 */
    private static int rawGetU24(ByteBuffer d, int off) {
        return (d.get(off) & 0xFF) | ((d.getShort(off + 1) & 0xFFFF) << 8);
    }

    /**
     * 未采用的优化（留档）：把 Trie 主循环的 {@code readU32} 换成不校验边界的
     * {@code d.getInt(off)}。已实测——V4 16.32M→16.29M、V6 4.86M→4.88M、解码密集
     * 路径差异也在噪声内，**吞吐零收益**。既然拿不到 measurable 收益，就不值得
     * 丢掉逐步 assertReadable 这道 fail-closed 防线（越界时它会把结构化
     * QzdbException 退化成 IndexOutOfBoundsException）。CIDR 反查的
     * walkV4Depth/walkV6Depth 里已有的裸读是基于同一套不变量的历史实现，不再扩散。
     */

    private static int readUintWidth(ByteBuffer d, int off, int width) {
        int need = width <= 1 ? 1 : (width == 2 ? 2 : (width == 3 ? 3 : 4));
        assertReadable(d, off, need);
        // 已在本方法开头 assertReadable 校验过边界，这里直接展开读取：
        // 不再经 readU16/readU24/readU32 二次校验（每条记录 25 字段 × 2 次多余比较）。
        if (width <= 1) return d.get(off) & 0xFF;
        if (width == 2) return d.getShort(off) & 0xFFFF;
        if (width == 3) return (d.get(off) & 0xFF) | ((d.getShort(off + 1) & 0xFFFF) << 8);
        // 宽度 4 返回原始 32 位（值 ≥ 2^31 时为负 int）：内部调用方只做
        // entryId <= 0 / 越界比较，负值与无符号大值的判定结果一致（均为 miss）；
        // 对外暴露的 RowIds 另提供 *Unsigned() 无符号视图。
        return d.getInt(off);
    }

    private static long readUintWidthUnsigned(ByteBuffer d, int off, int width) {
        int need = width <= 1 ? 1 : (width == 2 ? 2 : (width == 3 ? 3 : 4));
        assertReadable(d, off, need);
        if (width <= 1) return d.get(off) & 0xFFL;
        if (width == 2) return d.getShort(off) & 0xFFFFL;
        if (width == 3) return (d.get(off) & 0xFFL) | ((d.getShort(off + 1) & 0xFFFFL) << 8);
        return d.getInt(off) & 0xFFFFFFFFL;
    }

    /** Fail-Closed：读取前校验偏移/长度不越界，越界抛 QzdbException 而非原始 IndexOutOfBoundsException。 */
    private static void assertReadable(ByteBuffer d, int off, int need) {
        if (off < 0 || need < 0 || off + (long) need > d.limit()) {
            throw new QzdbException(ErrorCode.CORRUPTED,
                    String.format("Read out of bounds: off=%d need=%d limit=%d", off, need, d.limit()));
        }
    }
}
