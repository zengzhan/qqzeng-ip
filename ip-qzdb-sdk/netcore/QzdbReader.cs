namespace QQZeng.Qzdb;

using System.Buffers;
using System.Buffers.Binary;
using System.Numerics;
using System.Runtime.CompilerServices;
using System.Runtime.InteropServices;
using System.Text;
using System.Collections.Generic;
using System.IO;
using System.IO.MemoryMappedFiles;
using System.Threading;

/// <summary>
/// QZDB high-performance IP geolocation reader (.NET 10).
/// Lock-free snapshot architecture: queries never block each other; reload is atomic via Interlocked.Exchange.
/// </summary>
public sealed class QzdbReader : IDisposable
{
    private const int HeaderSize = 192;
    private const uint Sentinel = 0x80000000;
    private const uint SentinelMask24 = 0x7FFFFF;
    private const uint SentinelMask31 = 0x7FFFFFFF;
    private const int MaxPoolCount = 1 << 24;

    // ------------------------------------------------------------------
    // Edition registry (FORMAT §3.1 / §10.3).
    //
    // The file is self-describing: Header.VersionMask (offset 6) and every
    // GROUP_SCHEMA.groupId carry a one-hot edition bitmask. That bitmask — not
    // the field count — is the authoritative edition signal. EditionByBit is the
    // spec's bit -> name registry; adding a future edition means appending one
    // bit here and one row to EditionFieldNames, with no parser changes anywhere.
    // ------------------------------------------------------------------
    internal static readonly string[] EditionByBit = ["std", "asn", "pro", "max", "ult"]; // bit0..bit4

    /// <summary>Canonical field order per edition (FORMAT appendix 1). Used ONLY when a file
    /// carries no Metadata field_names; never overrides the file's own names.</summary>
    internal static readonly Dictionary<string, string[]> EditionFieldNames = new()
    {
        ["std"] = ["continent", "country_code", "country", "province", "city", "isp"],
        ["asn"] = ["continent", "country_code", "country", "isp", "asn", "as_name", "as_domain", "usage_type"],
        ["pro"] = ["continent", "country_code", "country", "province", "city", "district", "geo_id", "longitude", "latitude", "timezone", "isp"],
        ["max"] = ["continent", "country_code", "country", "province", "city", "district", "geo_id", "longitude", "latitude", "timezone", "isp", "asn", "as_name", "as_domain", "usage_type"],
        ["ult"] = ["continent", "continent_en", "country_code", "country_alpha3", "country", "country_en", "province", "province_en", "city", "city_en", "district", "district_en", "geo_id", "longitude", "latitude", "timezone", "languages", "currency_code", "phone_prefix", "emoji_flag", "isp", "asn", "as_name", "as_domain", "usage_type"],
    };

    // Provenance markers. Identical string values in all 8 SDKs so cross-language
    // verification can compare them directly.
    /// <summary>Edition came from VersionMask/groupId (authoritative).</summary>
    public const string EditionSourceVersionMask = "version_mask";
    /// <summary>Edition came from Metadata primary_version/version_list.</summary>
    public const string EditionSourceMetadata = "metadata";
    /// <summary>Edition was inferred from an unambiguous field count (last resort).</summary>
    public const string EditionSourceInferred = "inferred";
    /// <summary>Edition is genuinely undeterminable.</summary>
    public const string EditionSourceUnknown = "unknown";

    /// <summary>Field names came from the file's own Metadata.</summary>
    public const string FieldNamesSourceMetadata = "metadata";
    /// <summary>Field names came from the canonical table of a known edition.</summary>
    public const string FieldNamesSourceEdition = "edition";
    /// <summary>Field names are field_0..field_N-1 placeholders.</summary>
    public const string FieldNamesSourceSynthetic = "synthetic";

    /// <summary>Reverse index: field count -> edition, only when the count is unambiguous.</summary>
    private static readonly Dictionary<int, string?> EditionByFieldCount = BuildEditionByFieldCount();

    private static Dictionary<int, string?> BuildEditionByFieldCount()
    {
        var map = new Dictionary<int, string?>();
        foreach (var (edition, names) in EditionFieldNames)
            map[names.Length] = map.ContainsKey(names.Length) ? null : edition; // arity clash -> unusable
        return map;
    }

    /// <summary>Resolve a one-hot edition bitmask to its name, or "" if not one-hot.</summary>
    internal static string EditionFromMask(int mask)
    {
        if (mask <= 0 || (mask & (mask - 1)) != 0) return ""; // zero, or more than one bit set
        int bit = BitOperations.TrailingZeroCount(mask);
        return bit < EditionByBit.Length ? EditionByBit[bit] : "";
    }

    /// <summary>Return the sole entry of a comma-separated version_list, or null when it is not exactly one.</summary>
    private static string? SingleVersionToken(string versionList)
    {
        if (string.IsNullOrEmpty(versionList)) return null;
        string? only = null;
        foreach (var part in versionList.Split(','))
        {
            var t = part.Trim();
            if (t.Length == 0) continue;
            if (only != null) return null; // more than one
            only = t;
        }
        return only;
    }

    // Bounded, lock-free per-snapshot cache of resolved GeoInfo keyed by entryId.
    // Power of two; collisions cause a recompute, never a wrong value (see ResolveGeo).
    private const int GeoCacheSize = 1 << 14; // 16384 slots ≈ 196 KB per snapshot
    /// <summary>
    /// 4 路组相联的每一路数（与 Rust LocalGeo 同构）。真实大库（条目数 ≫ 16384）上
    /// 直映射的冲突抖动会把命中打回 miss（实测 ult/global 371k 条目：UNI 命中率
    /// ≈16%、每 op ≈165 B 分配；4 路后 ≈96%+、≈4 B），HIT26K 88→29 ns。
    /// </summary>
    internal const int GeoCacheWays = 4;

    private Snapshot? _activeSnapshot;
    private int _lifecycleState;
    private readonly object _lifecycleGate = new();

    private QzdbReader(Snapshot snap)
    {
        _activeSnapshot = snap;
    }

    /// <summary>Open a QZDB file with a copied, immutable snapshot.</summary>
    public static QzdbReader Open(string path, ReaderOptions? options = null)
    {
        ArgumentException.ThrowIfNullOrEmpty(path);
        var normalized = NormalizeOptions(options);
        var reader = new QzdbReader(LoadPath(path, normalized.GroupIndex, normalized.VerifyCrc));
        if (normalized.Warmup) reader.Warmup();
        return reader;
    }

    private static Snapshot LoadPath(string path, int groupIndex, bool verifyCrc)
    {
        try { return Snapshot.FromPath(path, groupIndex, verifyCrc); }
        catch (QzdbException) { throw; }
        catch (FileNotFoundException ex)
        {
            throw new QzdbException(ErrorCode.FileNotFound, $"QZDB file not found: {path}", ex);
        }
        catch (DirectoryNotFoundException ex)
        {
            throw new QzdbException(ErrorCode.FileNotFound, $"QZDB directory not found: {path}", ex);
        }
        catch (UnauthorizedAccessException ex)
        {
            throw new QzdbException(ErrorCode.FileNotFound, $"QZDB file is not readable: {path}", ex);
        }
    }

    /// <summary>Open a QZDB byte buffer. The input is copied before this method returns.</summary>
    public static QzdbReader OpenBuffer(byte[] buffer, ReaderOptions? options = null)
    {
        ArgumentNullException.ThrowIfNull(buffer);
        var normalized = NormalizeOptions(options);
        var reader = new QzdbReader(Snapshot.FromBuffer(buffer, normalized.GroupIndex, normalized.VerifyCrc));
        if (normalized.Warmup) reader.Warmup();
        return reader;
    }

    private static ReaderOptions NormalizeOptions(ReaderOptions? options)
    {
        options ??= new ReaderOptions();
        if (options.GroupIndex < 0)
            throw new QzdbException(ErrorCode.InvalidParam, "groupIndex cannot be negative");
        return options;
    }

    /// <summary>Volatile read of the active snapshot (acquire semantics for lock-free reload/dispose).</summary>
    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private Snapshot RequireSnapshot()
    {
        var s = Volatile.Read(ref _activeSnapshot);
        ObjectDisposedException.ThrowIf(s is null, this);
        return s!;
    }

    private static void EnsureLittleEndian()
    {
        EnsureLittleEndian(BitConverter.IsLittleEndian);
    }

    private static void EnsureLittleEndian(bool isLittleEndian)
    {
        if (!isLittleEndian)
            throw new QzdbException(ErrorCode.Unsupported, "Big-endian hosts are not supported");
    }

    /// <summary>
    /// Soft-fail snapshot read for Try* APIs: same Volatile acquire discipline as
    /// <see cref="RequireSnapshot"/> (ARM64 memory-model safety), returns null when
    /// disposed. 统一普通读 → Volatile.Read，消除混合读取纪律。
    /// </summary>
    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private Snapshot? TryGetSnapshot()
    {
        return Volatile.Read(ref _activeSnapshot);
    }

    #region Builder

    /// <summary>Fluent builder for constructing a <see cref="QzdbReader"/> from a file path or byte buffer, with optional groupIndex / verifyCrc.</summary>
    public sealed class Builder
    {
        internal string? _path;
        internal byte[]? _buffer;
        internal int _groupIndex;
        internal bool _verifyCrc = true;
        internal bool _warmup;

        /// <summary>Creates a builder that loads from the given file path.</summary>
        public Builder(string path) { _path = path ?? throw new ArgumentNullException(nameof(path)); }
        /// <summary>Creates a builder that loads from the given byte buffer.</summary>
        public Builder(byte[] buffer) { _buffer = buffer ?? throw new ArgumentNullException(nameof(buffer)); }
        /// <summary>Sets the group index to expose; returns this for chaining.</summary>
        public Builder GroupIndex(int idx) { _groupIndex = idx; return this; }
        /// <summary>Enables or disables CRC32 verification at open; returns this for chaining.</summary>
        public Builder VerifyCrc(bool enabled) { _verifyCrc = enabled; return this; }
        /// <summary>Enables or disables touch/warmup of index and jump table pages; returns this for chaining.</summary>
        public Builder Warmup(bool enabled = true) { _warmup = enabled; return this; }

        /// <summary>Builds and returns the configured <see cref="QzdbReader"/>.</summary>
        public QzdbReader Build()
        {
            if (_path != null)
                return Open(_path, new ReaderOptions { GroupIndex = _groupIndex, VerifyCrc = _verifyCrc, Warmup = _warmup });
            if (_buffer != null)
                return OpenBuffer(_buffer, new ReaderOptions { GroupIndex = _groupIndex, VerifyCrc = _verifyCrc, Warmup = _warmup });
            throw new QzdbException(ErrorCode.InvalidParam, "Neither file path nor buffer was provided");
        }
    }

    #endregion

    #region Core snapshot (immutable after construction)

    internal sealed class Snapshot
    {
        internal ReadOnlyMemory<byte> _data;
        internal int _dataLen;
        internal int _groupIndex;
        /// <summary>mmap 路径的稳定指针（byte[] 路径为 null，走 fixed）。
        /// 生命周期由 _dataOwner（MemoryManager→Memory→Span 引用链）保活：
        /// 读者持 Span/Memory 即保持映射可达，释放由 SafeHandle 终结器兜底。</summary>
        internal unsafe byte* _dataPtr;
        /// <summary>mmap 属主（MemoryManager，持有 view/mmf 句柄）；byte[] 路径为 null。</summary>
        internal MemoryManager<byte>? _dataOwner;

        internal int _flags;
        internal bool _hasV4, _hasV6, _v4Node24, _v6Node24;
        internal int _v6JumpBits, _poolCount, _poolIdxSize;
        internal int _rowCount, _v4NodeCount, _v6NodeCount, _ipRowSize, _buildDate;

        internal long _offRowSchema, _offGroupSchema;
        internal long _offV4Jump, _offV4Nodes, _offV6Jump, _offV6Nodes;
        internal long _offIPRow, _offGeoEntries, _offPools, _offMeta;

        internal int _rowGeoWidth, _rowAsnWidth, _rowUsageWidth;
        internal int _rowGeoOffset, _rowAsnOffset, _rowUsageOffset;

        internal int _actualGroups;
        internal int[] _groupFieldCounts = null!;
        internal long[] _groupEntryCounts = null!;
        internal int[] _groupDimMasks = null!;
        internal long[] _groupEntryOffsets = null!;
        internal int[] _groupStrides = null!;
        internal int[][] _groupFieldWidths = null!;
        internal int[][] _groupFieldOffsets = null!;
        internal bool[][] _groupFieldNative = null!;
        internal int[][] _groupFieldNativeType = null!;
        /// <summary>Per-group one-hot edition bitmask (GROUP_SCHEMA.groupId; 0 = not declared).</summary>
        internal int[] _groupIds = null!;
        /// <summary>Field names resolved per group — dimensionMask repair needs names of other groups too.</summary>
        internal string[][] _groupFieldNames = null!;

        internal string[][][] _pools = null!;
        internal string[] _fieldNames = null!;
        internal Dictionary<string, int> _normMap = null!;
        internal bool[] _numericFlags = null!;

        internal CacheEntry?[]? _cache;
        /// <summary>每组一个轮转替换游标；并发下非原子递增是良性的：仅影响淘汰选择，
        /// 槽位本身仍以「整对象引用 + 不可变 CacheEntry」发布。</summary>
        internal int[]? _cacheRot;

        internal string _version = "", _description = "", _dataMonth = "", _buildTimeStr = "", _edition = "", _scope = "";
        /// <summary>Header offset 6: file-level one-hot edition bitmask.</summary>
        internal int _versionMask;
        /// <summary>Which rule produced <see cref="_edition"/>.</summary>
        internal string _editionSource = EditionSourceUnknown;
        /// <summary>Whether <see cref="_fieldNames"/> was read from the file or filled in by the SDK.</summary>
        internal string _fieldNamesSource = FieldNamesSourceSynthetic;
        internal long _storedCrc;
        internal long? _canonicalCrc;

        /// <summary>
        /// Best-effort, idempotent release of the mmap view/handle (byte[]-backed
        /// snapshots have no owner and this is a no-op). Safe to call multiple
        /// times: MmapManager.Dispose(bool) guards on an internal _disposed flag.
        /// NOT safe to call while another thread may still be mid-TrieWalk against
        /// this exact snapshot instance — see the one-generation grace period in
        /// QzdbReader.PublishSnapshot/Dispose, which is what makes calling this
        /// safe in practice without per-query reference counting.
        /// </summary>
        internal void DisposeOwner() => ((IDisposable?)_dataOwner)?.Dispose();

        private static uint _warmupDrain;

        /// <summary>
        /// 主动触碰跳表与节点内存页（按 4096 字节步长），消除冷页在首查时的抖动。
        /// 在 Reload 中于 PublishSnapshot 前调用，确保新快照的页面已预热入 OS Page Cache。
        /// </summary>
        internal void Warmup()
        {
            var span = _data.Span;
            if (span.IsEmpty) return;
            const int PageSize = 4096;
            uint touchSum = 0;
            if (_hasV4 && _offV4Jump > 0)
            {
                long start = _offV4Jump;
                long end = Math.Min(span.Length, start + 65536L * 4);
                for (long p = start; p < end; p += PageSize) touchSum ^= span[(int)p];
                if (_v4NodeCount > 0 && _offV4Nodes > 0)
                {
                    long nStart = _offV4Nodes;
                    long nEnd = Math.Min(span.Length, nStart + (long)_v4NodeCount * (_v4Node24 ? 6 : 8));
                    for (long p = nStart; p < nEnd; p += PageSize) touchSum ^= span[(int)p];
                }
            }
            if (_hasV6 && _offV6Jump > 0)
            {
                long start = _offV6Jump;
                long end = Math.Min(span.Length, start + (1L << _v6JumpBits) * 4);
                for (long p = start; p < end; p += PageSize) touchSum ^= span[(int)p];
                if (_v6NodeCount > 0 && _offV6Nodes > 0)
                {
                    long nStart = _offV6Nodes;
                    long nEnd = Math.Min(span.Length, nStart + (long)_v6NodeCount * (_v6Node24 ? 6 : 8));
                    for (long p = nStart; p < nEnd; p += PageSize) touchSum ^= span[(int)p];
                }
            }
            Volatile.Write(ref _warmupDrain, touchSum);
            GC.KeepAlive(this);
        }

        internal sealed class CacheEntry
        {
            internal readonly uint Key;
            internal readonly GeoInfo Value;

            internal CacheEntry(uint key, GeoInfo value)
            {
                Key = key;
                Value = value;
            }
        }

        // CA2000: Roslyn loses track of disposal across 3-level nested try/catch + rethrow.
        // Every exception path below has a matching Dispose (fs's own catch, or once ownership
        // transfers to mmf/view they cascade-dispose fs). This is a known analyzer limitation.
#pragma warning disable CA2000
        public static unsafe Snapshot FromPath(string path, int groupIndex, bool verifyCrc)
        {
            // mmap 加载：122MB 库不再整块进 LOH（GC.AllocateUninitializedArray + ReadExactly
            // 的整文件读取与拷贝一并消除），且多进程可共享物理页。
            // FromBuffer 保留 byte[] 拷贝语义（契约要求）。
            //
            // 资源获取顺序必须是逐层 try/catch，而不是一次性把 fs/mmf/view
            // 都建好之后再统一 try：CreateFromFile(fs, ...) 对 0 字节文件会抛 ArgumentException，
            // 这时 fs 的所有权还没转移给 mmf（leaveOpen:false 只在构造成功后才生效），如果不单独
            // 包一层就会直接泄漏文件句柄；同理 CreateViewAccessor 抛异常时，mmf 已经成功持有
            // fs 的所有权，如果 mmf 在 try 块之外创建，mmf 本身（连带它托管的 fs）也会泄漏。
            var fs = File.OpenRead(path);
            try
            {
                if (fs.Length > int.MaxValue)
                    throw new QzdbException(ErrorCode.Corrupted, "QZDB file is too large");
                if (fs.Length == 0)
                    throw new QzdbException(ErrorCode.Corrupted, "QZDB file is empty");
                var len = (int)fs.Length;

                var mmf = MemoryMappedFile.CreateFromFile(fs, null, 0, MemoryMappedFileAccess.Read,
                    HandleInheritability.None, leaveOpen: false);
                // fs ownership transferred to mmf (leaveOpen:false). From here on,
                // mmf.Dispose() cascades to fs; no separate fs.Dispose() needed.
                try
                {
                    var view = mmf.CreateViewAccessor(0, len, MemoryMappedFileAccess.Read);
                    byte* ptr = null;
                    MmapManager? manager = null;
                    try
                    {
                        view.SafeMemoryMappedViewHandle.AcquirePointer(ref ptr);
                        manager = new MmapManager(mmf, view, ptr, len);
                        return new Snapshot(manager.Memory, manager.Pointer, manager, groupIndex, verifyCrc);
                    }
                    catch
                    {
                        if (manager != null)
                        {
                            // MmapManager 已接管 mmf/view/ptr 所有权：通过 Dispose() 释放并
                            // GC.SuppressFinalize，避免在 catch 提前 ReleasePointer 后终结器二次
                            // ReleasePointer 抛出 ObjectDisposedException 杀掉终结器线程。
                            ((IDisposable)manager).Dispose();
                        }
                        else
                        {
                            if (ptr != null) { try { view.SafeMemoryMappedViewHandle.ReleasePointer(); } catch { /* best effort */ } }
                            view.Dispose();
                            mmf.Dispose();
                        }
                        throw;
                    }
                }
                catch
                {
                    mmf.Dispose(); // cascades to fs
                    throw;
                }
            }
            catch
            {
                fs.Dispose(); // covers paths where ownership never transferred to mmf;
                              // if mmf was constructed, inner catch already disposed mmf+fs,
                              // double-Dispose is idempotent and safe.
                throw;
            }
        }
#pragma warning restore CA2000

        /// <summary>mmap 视图的 MemoryManager：内存由 OS 映射保持稳定（天然 pinned），
        /// 句柄释放走 SafeHandle 终结器（读者不再持 Span 后由 GC 兜底，与 Go 侧
        /// finalizer 模型同语义）。</summary>
        private sealed unsafe class MmapManager : MemoryManager<byte>
        {
            private readonly MemoryMappedFile _mmf;
            private readonly MemoryMappedViewAccessor _view;
            private readonly byte* _ptr;
            private readonly int _length;
            private bool _disposed;

            internal MmapManager(MemoryMappedFile mmf, MemoryMappedViewAccessor view, byte* ptr, int length)
            {
                _mmf = mmf; _view = view; _ptr = ptr; _length = length;
            }

            public override Memory<byte> Memory => CreateMemory(_length);
            internal byte* Pointer => _ptr;

            public override Span<byte> GetSpan() => new(_ptr, _length);
            public override MemoryHandle Pin(int elementIndex = 0) => new(_ptr + elementIndex, default, this);
            public override void Unpin() { }

            // Reload 换下的快照不会被显式 Dispose，只能靠 GC 回收。AcquirePointer 给
            // SafeMemoryMappedViewHandle 多加了一次引用计数，若无人调用 ReleasePointer，
            // 句柄自身的终结器只会把计数从 2 减到 1，永远走不到 munmap/UnmapViewOfFile：
            // 每次 Reload 都会永久泄漏一整份文件映射（实测 50 次 Reload + 完整 GC 后
            // /proc/self/maps 中残留 51 个映射），被 rename 覆盖的旧文件 inode/磁盘空间也随之无法释放。
            // 终结器在 Snapshot（及本对象）不可达后归还该引用；SafeHandle 是关键终结对象，
            // 保证晚于普通终结器运行，因此在此调用 ReleasePointer 是安全的。
            // CA2015：本类型的 Span 只在查询方法内部短暂存在、从不外泄；所有经 _dataPtr / _data.Span
            // 读映射内存的路径都在读完后 GC.KeepAlive(snapshot)，保证终结器不会早于最后一次读取运行。
#pragma warning disable CA2015
            ~MmapManager() => Dispose(false);
#pragma warning restore CA2015

            protected override void Dispose(bool disposing)
            {
                if (_disposed) return;
                _disposed = true;
                try { _view.SafeMemoryMappedViewHandle.ReleasePointer(); } catch { /* best effort */ }
                if (!disposing) return; // 终结路径：句柄由各自的 SafeHandle 终结器释放
                _view.Dispose();
                _mmf.Dispose();
            }
        }

        public static Snapshot FromBuffer(byte[] buffer, int groupIndex, bool verifyCrc)
        {
            var copy = GC.AllocateUninitializedArray<byte>(buffer.Length);
            Buffer.BlockCopy(buffer, 0, copy, 0, buffer.Length);
            return new Snapshot(copy, groupIndex, verifyCrc, true);
        }

        internal unsafe Snapshot(byte[] buffer, int groupIndex, bool verifyCrc, bool _)
            : this(buffer, null, null, groupIndex, verifyCrc)
        {
        }

        internal unsafe Snapshot(ReadOnlyMemory<byte> data, byte* dataPtr, MemoryManager<byte>? owner,
            int groupIndex, bool verifyCrc)
        {
            EnsureLittleEndian();
            _data = data;
            _dataPtr = dataPtr;
            _dataOwner = owner;
            _dataLen = data.Length;
            _groupIndex = groupIndex;

            ValidateHeader();
            ValidateSectionBounds();
            ParseRowSchema();
            ParseGroups();
            ParseMetadata();
            ParsePools();

            _cache = new CacheEntry?[GeoCacheSize * GeoCacheWays];
            _cacheRot = new int[GeoCacheSize];

            if (verifyCrc)
            {
                long calc = ComputeCanonicalCrc(this);
                _canonicalCrc = calc;
                if (calc != _storedCrc)
                    throw new QzdbException(ErrorCode.Corrupted,
                        $"CRC32 mismatch: stored=0x{_storedCrc:x8} calculated=0x{calc:x8}");
            }
        }

        #region Parse sub-methods

        internal void ValidateHeader()
        {
            if (_dataLen < HeaderSize) throw new QzdbException(ErrorCode.Corrupted, "File too small");
            if (_data.Span[0] != 'Q' || _data.Span[1] != 'Z' || _data.Span[2] != 'D' || _data.Span[3] != 'B')
                throw new QzdbException(ErrorCode.BadMagic, "Invalid magic");

            var span = _data.Span;
            int fmtVer = span[4];
            if (fmtVer != 1) throw new QzdbException(ErrorCode.Unsupported, $"Unsupported version: {fmtVer}");

            // VersionMask (offset 6): file-level one-hot edition bitmask, the
            // authoritative edition signal (FORMAT §3.1).
            _versionMask = BinaryPrimitives.ReadUInt16LittleEndian(span[6..]);

            _flags = BinaryPrimitives.ReadUInt16LittleEndian(span[8..]);
            _hasV4 = (_flags & 1) != 0;
            _hasV6 = (_flags & 2) != 0;
            _v4Node24 = (_flags & 0x10) != 0;
            _v6Node24 = (_flags & 0x20) != 0;

            _v6JumpBits = span[11];
            if (_v6JumpBits == 0) _v6JumpBits = 16;
            if (_v6JumpBits < 8 || _v6JumpBits > 20)
                throw new QzdbException(ErrorCode.InvalidParam, $"v6JumpBits out of range: {_v6JumpBits}");

            _poolCount = span[12];
            _poolIdxSize = span[13];
            if (_poolIdxSize != 2 && _poolIdxSize != 3)
                throw new QzdbException(ErrorCode.InvalidParam, $"poolIdxSize must be 2 or 3");

            _buildDate = BinaryPrimitives.ReadInt32LittleEndian(span[32..]);
            _rowCount = BinaryPrimitives.ReadInt32LittleEndian(span[20..]);
            _storedCrc = BinaryPrimitives.ReadUInt32LittleEndian(span[16..]) & 0xFFFFFFFF;

            int hs = BinaryPrimitives.ReadInt32LittleEndian(span[36..]);
            if (hs != HeaderSize) throw new QzdbException(ErrorCode.BadHeader, $"Unexpected header size: {hs}");

            _offRowSchema = BinaryPrimitives.ReadInt64LittleEndian(span[40..]);
            _offGroupSchema = BinaryPrimitives.ReadInt64LittleEndian(span[48..]);
            _offV4Jump = BinaryPrimitives.ReadInt64LittleEndian(span[64..]);
            _offV4Nodes = BinaryPrimitives.ReadInt64LittleEndian(span[72..]);
            _offV6Jump = BinaryPrimitives.ReadInt64LittleEndian(span[80..]);
            _offV6Nodes = BinaryPrimitives.ReadInt64LittleEndian(span[88..]);
            _offIPRow = BinaryPrimitives.ReadInt64LittleEndian(span[96..]);
            _offGeoEntries = BinaryPrimitives.ReadInt64LittleEndian(span[104..]);
            _offPools = BinaryPrimitives.ReadInt64LittleEndian(span[136..]);
            _offMeta = BinaryPrimitives.ReadInt64LittleEndian(span[144..]);

            _v4NodeCount = BinaryPrimitives.ReadInt32LittleEndian(span[152..]);
            _v6NodeCount = BinaryPrimitives.ReadInt32LittleEndian(span[156..]);
            if (_rowCount < 0 || _v4NodeCount < 0 || _v6NodeCount < 0)
                throw new QzdbException(ErrorCode.Corrupted, "Negative row or trie node count");

            _ipRowSize = BinaryPrimitives.ReadInt32LittleEndian(span[160..]);
            if (_ipRowSize < 1 || _ipRowSize > 64)
                throw new QzdbException(ErrorCode.InvalidParam, $"ipRowSize out of range: {_ipRowSize}");
        }

        internal void ValidateSectionBounds()
        {
            long dlen = _dataLen;
            int v4NodeSize = _v4Node24 ? 6 : 8;
            int v6NodeSize = _v6Node24 ? 6 : 8;
            if (_hasV4)
            {
                CheckSection(_offV4Jump, 65536L * 4, dlen, "v4_jump", required: true);
                if (_v4NodeCount > 0) CheckSection(_offV4Nodes, (long)_v4NodeCount * v4NodeSize, dlen, "v4_nodes", required: true);
            }
            if (_hasV6)
            {
                CheckSection(_offV6Jump, (1L << _v6JumpBits) * 4, dlen, "v6_jump", required: true);
                if (_v6NodeCount > 0) CheckSection(_offV6Nodes, (long)_v6NodeCount * v6NodeSize, dlen, "v6_nodes", required: true);
            }
            CheckSection(_offIPRow, (long)_rowCount * _ipRowSize, dlen, "ip_row", required: true);
            CheckSection(_offGeoEntries, 1, dlen, "geo_entries", required: true);
            if (_poolCount > 0) CheckSection(_offPools, 1, dlen, "pools", required: true);
            if (_offRowSchema > 0) CheckSection(_offRowSchema, 4, dlen, "row_schema", required: true);
            if (_offGroupSchema > 0) CheckSection(_offGroupSchema, 2, dlen, "group_schema", required: true);
            if (_offMeta > 0) CheckSection(_offMeta, 4, dlen, "meta", required: true);
        }

        [MethodImpl(MethodImplOptions.AggressiveInlining)]
        private static void CheckSection(long off, long size, long dlen, string name, bool required = false)
        {
            if ((!required && off == 0) || (off >= HeaderSize && size >= 0 && off <= dlen && size <= dlen - off))
                return;
            if (required || off != 0)
                throw new QzdbException(ErrorCode.Corrupted, $"Section {name} out of bounds");
        }

        internal void ParseRowSchema()
        {
            _rowGeoWidth = 3; _rowAsnWidth = 3; _rowUsageWidth = 0;
            _rowGeoOffset = 0; _rowAsnOffset = 3; _rowUsageOffset = 6;
            var span = _data.Span;
            if (_offRowSchema <= 0 || _offRowSchema + 4 > _dataLen) return;
            int sp = (int)_offRowSchema;
            int fCount = span[sp];
            int stride = span[sp + 1];
            if (fCount < 1 || fCount > 8 || sp + 4 + fCount * 4 > _dataLen || stride != _ipRowSize)
                throw new QzdbException(ErrorCode.Corrupted, "Invalid row schema");

            int g2 = 0, a2 = 0, u2 = 0, seenMask = 0;
            int go2 = 0, ao2 = 0, uo2 = 0;
            Span<bool> used = stride <= 64 ? stackalloc bool[stride] : new bool[stride];
            int wpos = sp + 4;
            bool ok = true;
            for (int i = 0; i < fCount; i++)
            {
                int fid = span[wpos];
                int w = span[wpos + 1];
                int foff = span[wpos + 2];
                if (w < 1 || w > 4 || foff + w > stride)
                {
                    ok = false;
                }
                else
                {
                    for (int b = foff; b < foff + w; b++)
                    {
                        if (used[b]) { ok = false; break; }
                        used[b] = true;
                    }
                }
                if (fid < 8)
                {
                    if ((seenMask & (1 << fid)) != 0) ok = false;
                    seenMask |= 1 << fid;
                }
                if (fid == 0) { g2 = w; go2 = foff; }
                else if (fid == 1) { a2 = w; ao2 = foff; }
                else if (fid == 2) { u2 = w; uo2 = foff; }
                wpos += 4;
            }
            if (!ok || g2 <= 0)
                throw new QzdbException(ErrorCode.Corrupted, "Invalid row schema widths or offsets");
            _rowGeoWidth = g2;
            _rowAsnWidth = a2;
            _rowUsageWidth = u2;
            _rowGeoOffset = go2;
            _rowAsnOffset = ao2;
            _rowUsageOffset = uo2;
        }

        internal void ParseGroups()
        {
            var span = _data.Span;
            int gCount = BinaryPrimitives.ReadInt32LittleEndian(span[164..]);
            if (gCount < 1 || gCount > 4)
                throw new QzdbException(ErrorCode.Corrupted, $"Invalid group count: {gCount}");

            long[] headerGeoOffsets = new long[4];
            for (int i = 0; i < 4; i++)
            {
                headerGeoOffsets[i] = ReadU48(span, 168 + i * 6);
            }

            int gmOff = checked((int)_offGeoEntries);
            if (gmOff < HeaderSize || gmOff >= _dataLen)
                throw new QzdbException(ErrorCode.Corrupted, "Group table is out of bounds");
            int tableGroups = span[gmOff];
            gmOff++;

            // 与 Go/Java/Node/Python/C/Rust/PHP 对齐：取 min(tableGroups, geoEntryGroupCount, 4)
            int groups = Math.Max(1, Math.Min(tableGroups, Math.Min(gCount, 4)));
            if (tableGroups < 1 || tableGroups > 4)
                throw new QzdbException(ErrorCode.Corrupted, $"Invalid group table count: {tableGroups}");
            if (_groupIndex < 0 || _groupIndex >= groups)
                throw new QzdbException(ErrorCode.InvalidParam, $"groupIndex {_groupIndex} out of range");

            _actualGroups = groups;
            _groupFieldCounts = new int[groups];
            _groupEntryCounts = new long[groups];
            _groupEntryOffsets = new long[groups];
            _groupDimMasks = new int[groups];
            _groupStrides = new int[groups];
            _groupFieldWidths = new int[groups][];
            _groupFieldOffsets = new int[groups][];
            _groupFieldNative = new bool[groups][];
            _groupFieldNativeType = new int[groups][];
            _groupIds = new int[groups];

            for (int gi = 0; gi < groups; gi++)
            {
                if (gmOff + 7 > _dataLen)
                    throw new QzdbException(ErrorCode.Corrupted, "Group table is truncated");
                _groupFieldCounts[gi] = span[gmOff];
                if (_groupFieldCounts[gi] < 1 || _groupFieldCounts[gi] > 256)
                    throw new QzdbException(ErrorCode.Corrupted, "Invalid group field count");
                gmOff++;
                _groupEntryCounts[gi] = BinaryPrimitives.ReadUInt32LittleEndian(span[gmOff..]) & 0xFFFFFFFF;
                gmOff += 4;
                _groupDimMasks[gi] = BinaryPrimitives.ReadUInt16LittleEndian(span[gmOff..]);
                gmOff += 2;
                _groupEntryOffsets[gi] = _offGeoEntries + headerGeoOffsets[gi];
            }

            ParseGroupSchema(span, groups);

            for (int g = 0; g < groups; g++)
            {
                int fc = _groupFieldCounts[g];
                if (_groupStrides[g] == 0) _groupStrides[g] = fc * _poolIdxSize;
                if (_groupFieldWidths[g] == null) _groupFieldWidths[g] = Enumerable.Repeat(_poolIdxSize, fc).ToArray();
                if (_groupFieldOffsets[g] == null)
                {
                    var o = new int[fc];
                    for (int i = 0; i < fc; i++) o[i] = i * _poolIdxSize;
                    _groupFieldOffsets[g] = o;
                }
                if (_groupFieldNative[g] == null) _groupFieldNative[g] = new bool[fc];
                if (_groupFieldNativeType[g] == null) _groupFieldNativeType[g] = new int[fc];
                if (_groupStrides[g] <= 0 || _groupStrides[g] > 4096)
                    throw new QzdbException(ErrorCode.Corrupted, "Invalid group stride");
                CheckSection(_groupEntryOffsets[g], _groupEntryCounts[g] * (long)_groupStrides[g], _dataLen,
                    $"group_{g}_entries", required: true);
            }
        }

        private void ParseGroupSchema(ReadOnlySpan<byte> span, int groups)
        {
            if (_offGroupSchema <= 0 || _offGroupSchema + 2 > _dataLen) return;
            int sp = (int)_offGroupSchema;
            int gsGroupCount = BinaryPrimitives.ReadUInt16LittleEndian(span[sp..]);
            if (gsGroupCount < groups)
                throw new QzdbException(ErrorCode.Corrupted,
                    $"Group schema covers {gsGroupCount} groups, metadata declares {groups}");
            int maxGsGroups = Math.Min(gsGroupCount, groups);
            sp += 2;
            for (int gi = 0; gi < maxGsGroups; gi++)
            {
                if (sp + 14 > _dataLen)
                    throw new QzdbException(ErrorCode.Corrupted, "Group schema is truncated");
                // groupId is this group's one-hot edition bitmask (FORMAT §3.1) — the
                // authoritative edition signal for the group, consumed by ParseMetadata().
                _groupIds[gi] = BinaryPrimitives.ReadUInt16LittleEndian(span[sp..]);
                sp += 2;
                int fldCount = BinaryPrimitives.ReadUInt16LittleEndian(span[sp..]);
                sp += 2;
                sp += 4;
                int stride = BinaryPrimitives.ReadInt32LittleEndian(span[sp..]);
                sp += 4;
                sp += 4;
                if (stride <= 0 || stride > 4096)
                    throw new QzdbException(ErrorCode.Corrupted, "Invalid group schema stride");

                if (fldCount != _groupFieldCounts[gi] || fldCount > 256 || sp + (long)fldCount * 12 > _dataLen)
                    throw new QzdbException(ErrorCode.Corrupted, "Invalid group schema field count");

                _groupStrides[gi] = stride;
                var widths = new int[fldCount];
                var offsets = new int[fldCount];
                var natives = new bool[fldCount];
                var natTypes = new int[fldCount];
                for (int fi = 0; fi < fldCount; fi++)
                {
                    // fieldId is just the slot ordinal (0..N-1); no cross-edition meaning.
                    sp += 2;
                    widths[fi] = span[sp];
                    if (widths[fi] is < 1 or > 8)
                        throw new QzdbException(ErrorCode.Corrupted, "Invalid group field width");
                    sp++;
                    int fieldFlags = span[sp];
                    sp++;
                    bool native = (fieldFlags & 0x01) != 0;
                    int nativeType = (fieldFlags >> 1) & 0x03;
                    if ((!native && widths[fi] > 4) ||
                        (native && nativeType == 1 && widths[fi] is not (4 or 8)) ||
                        (native && nativeType != 1 && widths[fi] > 4))
                        throw new QzdbException(ErrorCode.Corrupted, "Invalid native field width");
                    natives[fi] = native;
                    natTypes[fi] = nativeType;
                    offsets[fi] = BinaryPrimitives.ReadInt32LittleEndian(span[sp..]);
                    if (offsets[fi] < 0 || offsets[fi] > stride - widths[fi])
                        throw new QzdbException(ErrorCode.Corrupted, "Group field exceeds stride");
                    sp += 4;
                    sp += 4;
                }
                _groupFieldWidths[gi] = widths;
                _groupFieldOffsets[gi] = offsets;
                _groupFieldNative[gi] = natives;
                _groupFieldNativeType[gi] = natTypes;
            }
        }

        internal void ParseMetadata()
        {
            var span = _data.Span;
            _version = "";
            _description = "";
            _dataMonth = "";
            _buildTimeStr = "";
            _edition = "";
            _scope = "";

            string[]? metaFields = null;
            if ((_flags & 4) != 0 && _offMeta > 0 && _offMeta + 4 <= _dataLen)
            {
                int cursor = (int)_offMeta;
                while (cursor + 4 <= _dataLen)
                {
                    int type = span[cursor];
                    int length = BinaryPrimitives.ReadUInt16LittleEndian(span[(cursor + 2)..]);
                    if (type == 0 || length == 0) break;
                    if (cursor + 4L + length > _dataLen)
                        throw new QzdbException(ErrorCode.Corrupted, "Metadata record is truncated");
                    var val = Encoding.UTF8.GetString(span.Slice(cursor + 4, length));
                    switch (type)
                    {
                        case 1: _version = val; break;
                        case 2:
                            metaFields = val.Split('|');
                            if (metaFields.Length == 1) metaFields = val.Split(',');
                            break;
                        case 3: _description = val; break;
                        case 4: _edition = val; break; // legacy primary edition/version
                        case 5: _dataMonth = val; break; // v2.4 explicit data month
                        case 6: _scope = val; break; // v2.4 explicit scope
                    }
                    cursor += 4 + length;
                }
            }

            // --- Resolve edition + field names for every group ------------------
            //
            // Both answers come only from what the file declares about itself, with an
            // identical priority order in all 8 SDKs (FORMAT §10.3):
            //
            //   edition      1. GROUP_SCHEMA.groupId / Header.VersionMask one-hot bit
            //                2. Metadata primary_version, or a single-entry version_list
            //                3. unambiguous field-count match (last resort)
            //                4. "" (unknown) — we do not invent an answer
            //   fieldNames   1. Metadata field_names, when its arity matches the group
            //                2. canonical table for a *known* edition of matching arity
            //                3. field_0..field_N-1 placeholders
            //
            // EditionSource / FieldNamesSource report which rule fired, so callers can
            // tell a name read off disk from one filled in by the SDK.
            string metaPrimary = _edition; // Metadata type=4, captured above
            _groupFieldNames = new string[_actualGroups][];
            var groupEditions = new string[_actualGroups];
            var groupEditionSources = new string[_actualGroups];
            var groupNameSources = new string[_actualGroups];

            for (int g = 0; g < _actualGroups; g++)
            {
                int nFields = _groupFieldCounts[g];

                // edition: this group's own bitmask first, then the file-level mask.
                int mask = _groupIds[g] != 0 ? _groupIds[g] : _versionMask;
                string edition = EditionFromMask(mask);
                string source = EditionSourceVersionMask;
                if (edition.Length == 0)
                {
                    edition = metaPrimary.Trim();
                    if (edition.Length == 0)
                        edition = SingleVersionToken(_version) ?? "";
                    if (edition.Length != 0) source = EditionSourceMetadata;
                }
                if (edition.Length == 0)
                {
                    edition = EditionByFieldCount.TryGetValue(nFields, out var byCount) && byCount != null
                        ? byCount
                        : "";
                    source = edition.Length == 0 ? EditionSourceUnknown : EditionSourceInferred;
                }

                // field names
                string[] names;
                string namesSource;
                if (metaFields != null && metaFields.Length == nFields)
                {
                    names = (string[])metaFields.Clone();
                    namesSource = FieldNamesSourceMetadata;
                }
                else if (EditionFieldNames.TryGetValue(edition, out var canonical) && canonical.Length == nFields)
                {
                    names = (string[])canonical.Clone();
                    namesSource = FieldNamesSourceEdition;
                }
                else
                {
                    names = new string[nFields];
                    for (int i = 0; i < nFields; i++) names[i] = $"field_{i}";
                    namesSource = FieldNamesSourceSynthetic;
                }

                _groupFieldNames[g] = names;
                groupEditions[g] = edition;
                groupEditionSources[g] = source;
                groupNameSources[g] = namesSource;
            }

            int gi2 = _groupIndex >= 0 && _groupIndex < _actualGroups ? _groupIndex : 0;
            _fieldNames = _groupFieldNames[gi2];
            _edition = groupEditions[gi2];
            _editionSource = groupEditionSources[gi2];
            _fieldNamesSource = groupNameSources[gi2];

            _normMap = GeoInfo.BuildNormalizedMap(_fieldNames);
            _numericFlags = new bool[_fieldNames.Length];
            for (int i = 0; i < _fieldNames.Length; i++)
                _numericFlags[i] = GeoInfo.IsNumericFieldName(_fieldNames[i]);

            // Repair dimensionMask (§5.4 / §6.2).
            //
            // A valid current-format file always stores a non-zero dimensionMask, so this
            // normally does nothing. When a group's mask is 0 (malformed/legacy), derive it
            // from that group's *resolved field names* — never from fieldId (just a slot
            // ordinal) and never from the group index (the real asn file keeps its asn group
            // at index 0 with a stored mask of 0x02, so an index rule would be wrong).
            string asnKey = GeoInfo.NormalizeKey("asn");
            for (int g = 0; g < _actualGroups; g++)
            {
                if (_groupDimMasks[g] != 0) continue;
                bool hasAsn = false;
                foreach (var fn in _groupFieldNames[g])
                {
                    if (GeoInfo.NormalizeKey(fn) == asnKey) { hasAsn = true; break; }
                }
                _groupDimMasks[g] = hasAsn ? 0x02 : 0x01;
            }

            if (_buildDate > 0)
            {
                int y = _buildDate / 10000;
                int m = (_buildDate / 100) % 100;
                int dd = _buildDate % 100;
                if (_dataMonth.Length == 0) _dataMonth = $"{y:D4}-{m:D2}";
                _buildTimeStr = $"{y:D4}-{m:D2}-{dd:D2}";
            }
        }

        internal void ParsePools()
        {
            var span = _data.Span;
            _pools = new string[_actualGroups][][];
            if (_offPools <= 0) return;

            long poolCursor = _offPools;
            long poolEnd = _offMeta > 0 ? _offMeta : _dataLen;
            if (poolEnd < poolCursor)
                throw new QzdbException(ErrorCode.Corrupted, "Pool section precedes its start");

            for (int g = 0; g < _actualGroups; g++)
            {
                int fieldCount = _groupFieldCounts[g];
                var groupPoolList = new string[fieldCount][];
                bool[] natives = _groupFieldNative[g];

                for (int f = 0; f < fieldCount; f++)
                {
                    if (natives.Length > f && natives[f]) { groupPoolList[f] = []; continue; }
                    if (poolCursor < HeaderSize || poolCursor > poolEnd || poolEnd - poolCursor < 4)
                        throw new QzdbException(ErrorCode.Corrupted, "Pool header is out of bounds");

                    int count = BinaryPrimitives.ReadInt32LittleEndian(span[(int)poolCursor..]);
                    poolCursor += 4;
                    if (_offRowSchema > 0)
                    {
                        if (poolEnd - poolCursor < 4) throw new QzdbException(ErrorCode.Corrupted, "Pool header is truncated");
                        poolCursor += 4;
                    }
                    if (count < 0 || count > MaxPoolCount)
                        throw new QzdbException(ErrorCode.Corrupted, "Invalid pool count");
                    if (count == 0) { groupPoolList[f] = []; continue; }

                    int cnt = count;
                    long indexBytes = ((long)count + 1) * 4;
                    if (indexBytes > poolEnd - poolCursor)
                        throw new QzdbException(ErrorCode.Corrupted, "Pool index table is out of bounds");
                    long stringDataStart = poolCursor + indexBytes;

                    // 偏移表是累积结构：offsets[i+1] >= offsets[i]。单调性必须跨条目强制，
                    // 只做单条 [strOff, nextOff] 合法性判断是不够的 —— 伪造表可让每一项都取
                    // [0, sectionLen]，逐条都"合法"，但 count 段 × section 长度会放大成 GB 级
                    // UTF8.GetString 分配（同类构造实测达 7.2 GB → OOM）。
                    // 加上 strOff >= prevEnd 后各段互不重叠，总解码量必 <= section 长度。
                    var strings = new string[cnt];
                    bool isUsage = _groupFieldNames != null && g < _groupFieldNames.Length && f < _groupFieldNames[g].Length
                        && string.Equals(GeoInfo.NormalizeKey(_groupFieldNames[g][f]), "usagetype", StringComparison.Ordinal);
                    int prevEnd = 0;
                    for (int i = 0; i < cnt; i++)
                    {
                        int strOff = BinaryPrimitives.ReadInt32LittleEndian(span[(int)(poolCursor + i * 4)..]);
                        int nextOff = BinaryPrimitives.ReadInt32LittleEndian(span[(int)(poolCursor + (i + 1) * 4)..]);
                        if (strOff < prevEnd || nextOff < strOff || stringDataStart + nextOff > poolEnd)
                            throw new QzdbException(ErrorCode.Corrupted, "Pool string offset is out of bounds");
                        prevEnd = nextOff;
                        int len = nextOff - strOff;
                        string val = len == 0 ? "" : Encoding.UTF8.GetString(span.Slice((int)(stringDataStart + strOff), len));
                        if (isUsage && val == "Unknown") val = "";
                        strings[i] = val;
                    }
                    groupPoolList[f] = strings;
                    int finalOffset = BinaryPrimitives.ReadInt32LittleEndian(span[(int)(poolCursor + count * 4)..]);
                    if (finalOffset < 0 || stringDataStart + finalOffset > poolEnd)
                        throw new QzdbException(ErrorCode.Corrupted, "Pool terminator offset is out of bounds");
                    poolCursor = stringDataStart + finalOffset;
                }
                _pools[g] = groupPoolList;
            }
        }

        #endregion

        #region Helpers

        [MethodImpl(MethodImplOptions.AggressiveInlining)]
        private static long ReadU48(ReadOnlySpan<byte> s, int off) =>
            (s[off] | ((long)s[off + 1] << 8) | ((long)s[off + 2] << 16) |
             ((long)s[off + 3] << 24) | ((long)s[off + 4] << 32) | ((long)s[off + 5] << 40));

        #endregion
    }

    #endregion

    #region Public query API (lock-free, no contention)

    /// <summary>Resolves an IP string to a GeoInfo. Returns null on miss; throws QzdbException(InvalidIp) on malformed input.</summary>
    public GeoInfo? Find(string ipStr) => Find(ipStr.AsSpan());

    /// <summary>Resolves an IP character span to a GeoInfo. Returns null on miss; throws QzdbException(InvalidIp) on malformed input.</summary>
    public GeoInfo? Find(ReadOnlySpan<char> ipSpan)
    {
        var snap = RequireSnapshot();
        if (ipSpan.IsEmpty || !TryParseIp(ipSpan, out var v4, out var v6High, out var v6Low, out var isV4))
            throw new QzdbException(ErrorCode.InvalidIp, $"Invalid IP address: '{ipSpan.ToString()}'");

        if (isV4)
        {
            uint rowId = TrieWalkV4(snap, v4);
            return rowId > 0 ? ResolveRowId(snap, rowId) : null;
        }
        else
        {
            uint rowId = TrieWalkV6(snap, v6High, v6Low);
            return rowId > 0 ? ResolveRowId(snap, rowId) : null;
        }
    }

    /// <summary>Resolves a System.Net.IPAddress to a GeoInfo. Returns null on miss; throws QzdbException(InvalidIp) on malformed input.</summary>
    public GeoInfo? Find(System.Net.IPAddress address)
    {
        ArgumentNullException.ThrowIfNull(address);
        Span<byte> bytes = stackalloc byte[16];
        if (address.TryWriteBytes(bytes, out int written))
        {
            return Find(bytes[..written]);
        }
        return null;
    }

    /// <summary>Resolves raw IP bytes (4 or 16) to a GeoInfo. Returns null on miss; throws QzdbException(InvalidIp) for a wrong length.</summary>
    public GeoInfo? Find(ReadOnlySpan<byte> ipBytes)
    {
        var snap = RequireSnapshot();
        if (ipBytes.Length != 4 && ipBytes.Length != 16)
            throw new QzdbException(ErrorCode.InvalidIp, "IP bytes must contain exactly 4 or 16 bytes");

        uint rowId = 0;
        if (ipBytes.Length == 16)
        {
            if (IsV4Mapped(ipBytes))
            {
                rowId = TrieWalkV4(snap, V4FromMapped(ipBytes));
            }
            else
            {
                ulong hi = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[..8]);
                ulong lo = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[8..]);
                rowId = TrieWalkV6(snap, hi, lo);
            }
        }
        else
        {
            uint v4 = BinaryPrimitives.ReadUInt32BigEndian(ipBytes);
            rowId = TrieWalkV4(snap, v4);
        }

        return rowId > 0 ? ResolveRowId(snap, rowId) : null;
    }

    /// <summary>Attempts to resolve an IP string; returns false on miss or malformed input (no exception).</summary>
    public bool TryFind(string ipStr, out GeoInfo? info) => TryFind(ipStr.AsSpan(), out info);

    /// <summary>Attempts to resolve an IP span; returns false on miss or malformed input (no exception).</summary>
    public bool TryFind(ReadOnlySpan<char> ipSpan, out GeoInfo? info)
    {
        var snap = TryGetSnapshot();
        if (snap == null || ipSpan.IsEmpty || !TryParseIp(ipSpan, out var v4, out var v6High, out var v6Low, out var isV4))
        {
            info = null;
            return false;
        }

        uint rowId = isV4 ? TrieWalkV4(snap, v4) : TrieWalkV6(snap, v6High, v6Low);
        if (rowId == 0)
        {
            info = null;
            return false;
        }

        info = ResolveRowId(snap, rowId);
        return info != null;
    }

    /// <summary>Attempts to resolve IP bytes; returns false on miss or wrong length (no exception).</summary>
    public bool TryFind(ReadOnlySpan<byte> ipBytes, out GeoInfo? info)
    {
        var snap = TryGetSnapshot();
        if (snap == null || (ipBytes.Length != 4 && ipBytes.Length != 16))
        {
            info = null;
            return false;
        }

        uint rowId = 0;
        if (ipBytes.Length == 16)
        {
            if (IsV4Mapped(ipBytes))
            {
                rowId = TrieWalkV4(snap, V4FromMapped(ipBytes));
            }
            else
            {
                ulong hi = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[..8]);
                ulong lo = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[8..]);
                rowId = TrieWalkV6(snap, hi, lo);
            }
        }
        else
        {
            uint v4 = BinaryPrimitives.ReadUInt32BigEndian(ipBytes);
            rowId = TrieWalkV4(snap, v4);
        }

        if (rowId == 0)
        {
            info = null;
            return false;
        }

        info = ResolveRowId(snap, rowId);
        return info != null;
    }

    /// <summary>Resolves IP bytes to a GeoInfo; a null argument throws QzdbException(InvalidIp). Returns null on miss.</summary>
    public GeoInfo? FindBytes(byte[]? ipBytes)
    {
        if (ipBytes == null)
            throw new QzdbException(ErrorCode.InvalidIp, "IP bytes must not be null");
        return Find(ipBytes.AsSpan());
    }

    /// <summary>Returns the pipe-delimited result for an IP string; "" on miss or malformed input.</summary>
    public string FindStr(string ipStr) => FindStr(ipStr.AsSpan());

    /// <summary>Returns the pipe-delimited result for an IP span; "" on miss or malformed input.</summary>
    public string FindStr(ReadOnlySpan<char> ipSpan)
    {
        var snap = TryGetSnapshot();
        if (snap == null || ipSpan.IsEmpty || !TryParseIp(ipSpan, out var v4, out var v6High, out var v6Low, out var isV4))
            return string.Empty;

        uint rowId = isV4 ? TrieWalkV4(snap, v4) : TrieWalkV6(snap, v6High, v6Low);
        if (rowId == 0) return string.Empty;

        var info = ResolveRowId(snap, rowId);
        return info == null ? string.Empty : info.ToPipe();
    }

    /// <summary>Returns the pipe-delimited result for IP bytes; "" on miss or wrong length.</summary>
    public string FindStr(ReadOnlySpan<byte> ipBytes)
    {
        var snap = TryGetSnapshot();
        if (snap == null || (ipBytes.Length != 4 && ipBytes.Length != 16))
            return string.Empty;

        uint rowId = 0;
        if (ipBytes.Length == 16)
        {
            if (IsV4Mapped(ipBytes))
            {
                rowId = TrieWalkV4(snap, V4FromMapped(ipBytes));
            }
            else
            {
                ulong hi = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[..8]);
                ulong lo = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[8..]);
                rowId = TrieWalkV6(snap, hi, lo);
            }
        }
        else
        {
            uint v4 = BinaryPrimitives.ReadUInt32BigEndian(ipBytes);
            rowId = TrieWalkV4(snap, v4);
        }

        if (rowId == 0) return string.Empty;
        var info = ResolveRowId(snap, rowId);
        return info == null ? string.Empty : info.ToPipe();
    }

    /// <summary>Returns the internal row id for an IP string; 0 on miss or malformed input.</summary>
    public uint LookupRowId(string ipStr) => LookupRowId(ipStr.AsSpan());

    /// <summary>Returns the internal row id for an IP span; 0 on miss or malformed input.</summary>
    public uint LookupRowId(ReadOnlySpan<char> ipSpan)
    {
        if (ipSpan.IsEmpty) return 0;
        if (!TryParseIp(ipSpan, out var v4, out var v6High, out var v6Low, out var isV4)) return 0;
        var snap = TryGetSnapshot();
        if (snap == null) return 0;
        return isV4 ? TrieWalkV4(snap, v4) : TrieWalkV6(snap, v6High, v6Low);
    }

    /// <summary>Returns the internal row id for IP bytes; 0 on miss or wrong length.</summary>
    public uint LookupRowId(ReadOnlySpan<byte> ipBytes)
    {
        if (ipBytes.Length != 4 && ipBytes.Length != 16) return 0;
        var snap = TryGetSnapshot();
        if (snap == null) return 0;

        if (ipBytes.Length == 16)
        {
            if (IsV4Mapped(ipBytes))
                return TrieWalkV4(snap, V4FromMapped(ipBytes));

            ulong hi = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[..8]);
            ulong lo = BinaryPrimitives.ReadUInt64BigEndian(ipBytes[8..]);
            return TrieWalkV6(snap, hi, lo);
        }
        else
        {
            uint v4 = BinaryPrimitives.ReadUInt32BigEndian(ipBytes);
            return TrieWalkV4(snap, v4);
        }
    }


    /// <summary>Strict IP address parsing helper (zero-allocation).</summary>
    public static bool ParseIp(ReadOnlySpan<char> ipSpan, out uint v4, out ulong v6High, out ulong v6Low, out bool isV4)
    {
        return TryParseIp(ipSpan, out v4, out v6High, out v6Low, out isV4);
    }

    /// <summary>Resolves an IPv4 uint (host order) to a GeoInfo. Returns null on miss; throws if the reader is disposed.</summary>
    public GeoInfo? FindUint(uint ipInt)
    {
        var snap = RequireSnapshot();
        uint rowId = TrieWalkV4(snap, ipInt);
        return rowId > 0 ? ResolveRowId(snap, rowId) : null;
    }

    /// <summary>Resolves an IPv6 address from its high/low 64-bit integers to a GeoInfo. Returns null on miss.</summary>
    public GeoInfo? Find(ulong ipHigh, ulong ipLow)
    {
        var snap = RequireSnapshot();
        uint rowId = TrieWalkV6(snap, ipHigh, ipLow);
        return rowId > 0 ? ResolveRowId(snap, rowId) : null;
    }

    /// <summary>Returns the internal row id for an IPv4 uint; 0 after Dispose (soft-fail).</summary>
    public uint LookupRowIdUint(uint ipInt)
    {
        // Lookup* family convention: soft-fail (return 0) after Dispose,
        // not throw like Find* family. Use _activeSnapshot directly.
        var snap = TryGetSnapshot();
        return snap == null ? 0u : TrieWalkV4(snap, ipInt);
    }

    /// <summary>Returns the internal row id for an IPv6 address; 0 after Dispose (soft-fail).</summary>
    public uint LookupRowId(ulong ipHigh, ulong ipLow)
    {
        var snap = TryGetSnapshot();
        return snap == null ? 0u : TrieWalkV6(snap, ipHigh, ipLow);
    }

    /// <summary>Returns the internal row id for IP bytes; 0 on null, miss, or wrong length.</summary>
    public uint LookupRowIdBytes(byte[]? ipBytes)
    {
        if (ipBytes == null) return 0;
        // Same: LookupRowIdBytes belongs to the Lookup* soft-fail family.
        var snap = TryGetSnapshot();
        if (snap == null) return 0;

        if (ipBytes.Length == 16)
        {
            if (IsV4Mapped(ipBytes)) return TrieWalkV4(snap, V4FromMapped(ipBytes));
            var (hi, lo) = V6FromBytes(ipBytes);
            return TrieWalkV6(snap, hi, lo);
        }
        if (ipBytes.Length == 4)
        {
            uint v4 = (uint)((ipBytes[0] << 24) | (ipBytes[1] << 16) | (ipBytes[2] << 8) | ipBytes[3]);
            return TrieWalkV4(snap, v4);
        }
        return 0;
    }

    /// <summary>Returns the CIDR of the most specific network containing the IP; "" on miss or malformed input.</summary>
    public string LookupCidr(string ipStr)
    {
        if (string.IsNullOrEmpty(ipStr)) return "";
        if (!TryParseIp(ipStr, out var v4, out var v6High, out var v6Low, out var isV4)) return "";

        var snap = Volatile.Read(ref _activeSnapshot);
        if (snap == null) return "";

        if (isV4)
        {
            int n = TrieWalkV4PrefixLen(snap, v4);
            return n < 0 ? "" : FormatV4Cidr(v4, n);
        }
        int n6 = TrieWalkV6PrefixLen(snap, v6High, v6Low);
        return n6 < 0 ? "" : FormatV6Cidr(v6High, v6Low, n6);
    }

    /// <summary>Returns the CIDR for an IPv4 uint; "" on miss.</summary>
    public string LookupCidrUint(uint ipInt)
    {
        var snap = Volatile.Read(ref _activeSnapshot);
        if (snap == null) return "";
        int n = TrieWalkV4PrefixLen(snap, ipInt);
        return n < 0 ? "" : FormatV4Cidr(ipInt, n);
    }

    /// <summary>Returns the CIDR for IP bytes (4 or 16, IPv4-mapped downgraded); "" on null, miss, or wrong length.</summary>
    public string LookupCidrBytes(byte[]? ipBytes)
    {
        if (ipBytes == null) return "";
        var snap = Volatile.Read(ref _activeSnapshot);
        if (snap == null) return "";

        if (ipBytes.Length == 16)
        {
            if (IsV4Mapped(ipBytes))
            {
                uint v4 = V4FromMapped(ipBytes);
                int n4 = TrieWalkV4PrefixLen(snap, v4);
                return n4 < 0 ? "" : FormatV4Cidr(v4, n4);
            }
            var (hi, lo) = V6FromBytes(ipBytes);
            int n6 = TrieWalkV6PrefixLen(snap, hi, lo);
            return n6 < 0 ? "" : FormatV6Cidr(hi, lo, n6);
        }
        if (ipBytes.Length == 4)
        {
            uint v4 = (uint)((ipBytes[0] << 24) | (ipBytes[1] << 16) | (ipBytes[2] << 8) | ipBytes[3]);
            int n4 = TrieWalkV4PrefixLen(snap, v4);
            return n4 < 0 ? "" : FormatV4Cidr(v4, n4);
        }
        return "";
    }

    #region Single-field fast path

    /// <summary>Resolves a field name to its file-order index without allocating (normalization done in-place). Returns -1 when unknown.</summary>
    public int FieldIndex(string field)
    {
        var snap = RequireSnapshot();
        return FieldIndexCore(snap, field);
    }

    private static int FieldIndexCore(Snapshot snap, string? field)
    {
        if (string.IsNullOrEmpty(field)) return -1;
        bool alreadyNormalized = true;
        for (int i = 0; i < field!.Length; i++)
        {
            char c = field[i];
            if (c == '_' || c == '-' || (c >= 'A' && c <= 'Z')) { alreadyNormalized = false; break; }
        }
        if (alreadyNormalized)
            return snap._normMap.TryGetValue(field, out int idx) ? idx : -1;

        var names = snap._fieldNames;
        for (int i = 0; i < names.Length; i++)
        {
            if (NormalizedEquals(field, names[i])) return i;
        }
        return -1;
    }

    /// <summary>Zero-allocation normalized comparison (lowercase ASCII, '_'/'-' ignored).</summary>
    private static bool NormalizedEquals(string key, string? target)
    {
        if (target == null) return false;
        int j = 0;
        for (int i = 0; i < key.Length; i++)
        {
            char c = key[i];
            if (c == '_' || c == '-') continue;
            if (c >= 'A' && c <= 'Z') c = (char)(c + 32);
            while (j < target.Length && (target[j] == '_' || target[j] == '-')) j++;
            if (j >= target.Length) return false;
            char t = target[j];
            if (t >= 'A' && t <= 'Z') t = (char)(t + 32);
            if (c != t) return false;
            j++;
        }
        while (j < target.Length && (target[j] == '_' || target[j] == '-')) j++;
        return j == target.Length;
    }

    /// <summary>
    /// 单字段零分配查询：只读目标 GeoEntry 字段并直接返回池内 string 引用，
    /// 不构造 GeoInfo、不写解码缓存。未知字段/未命中返回 null；非法 IP 抛
    /// QzdbException(InvalidIp)（与 Find/FindFields 一致）。字段名归一化规则与
    /// Get/HasField 一致。原生数值字段仍需格式化字符串。
    /// </summary>
    public string? FindField(string ipStr, string field) => FindField(ipStr.AsSpan(), field);

    /// <summary>单字段零分配查询（ReadOnlySpan 重载）。</summary>
    public string? FindField(ReadOnlySpan<char> ipSpan, string field)
    {
        var snap = RequireSnapshot();
        int fi = FieldIndexCore(snap, field);
        if (fi < 0) return null;
        return FindFieldByIndex(snap, ipSpan, fi);
    }

    /// <summary>按预解析下标单字段直出；典型用法见 <see cref="FieldIndex"/>。</summary>
    public string? FindFieldByIndex(string ipStr, int fieldIndex) => FindFieldByIndex(ipStr.AsSpan(), fieldIndex);

    /// <summary>按预解析下标单字段直出。</summary>
    public string? FindFieldByIndex(ReadOnlySpan<char> ipSpan, int fieldIndex)
    {
        var snap = RequireSnapshot();
        if (fieldIndex < 0) return null;
        return FindFieldByIndex(snap, ipSpan, fieldIndex);
    }

    private static unsafe string? FindFieldByIndex(Snapshot snap, ReadOnlySpan<char> ipSpan, int fieldIndex)
    {
        if (ipSpan.IsEmpty || !TryParseIp(ipSpan, out var v4, out var v6High, out var v6Low, out var isV4))
            throw new QzdbException(ErrorCode.InvalidIp, $"Invalid IP address: '{ipSpan.ToString()}'");

        uint rowId = isV4 ? TrieWalkV4(snap, v4) : TrieWalkV6(snap, v6High, v6Low);
        if (rowId == 0) return null;

        if (snap._dataPtr != null)
            return ResolveFieldCore(snap, snap._dataPtr, rowId, fieldIndex);
        fixed (byte* bp = snap._data.Span)
            return ResolveFieldCore(snap, bp, rowId, fieldIndex);
    }

    private static unsafe string? ResolveFieldCore(Snapshot snap, byte* bp, uint rowId, int fi)
    {
        uint entryId = SelectEntryId(snap, bp, rowId);
        if (entryId == 0) return null;
        int gi = snap._groupIndex;
        if ((uint)gi >= (uint)snap._groupFieldCounts.Length) return null;
        if (fi >= snap._groupFieldCounts[gi]) return null;
        if (entryId >= snap._groupEntryCounts[gi]) return null;

        int stride = snap._groupStrides[gi];
        if (stride <= 0) return null;
        long entryOff = snap._groupEntryOffsets[gi] + (long)entryId * stride;
        if (entryOff < 0 || entryOff + stride > snap._dataLen) return null;

        int w = snap._groupFieldWidths[gi][fi];
        int off = snap._groupFieldOffsets[gi][fi];
        bool native = snap._groupFieldNative[gi][fi];
        int nt = native ? snap._groupFieldNativeType[gi][fi] : 0;
        // 原生浮点按 float32(4) / float64(8) 取整宽；其余（池下标 / 原生整数）与
        // ReadUintWidth 同口径（width>3 读 4 字节，值域恒为 u32）。
        int need = native && nt == 1 ? (w == 4 ? 4 : 8)
                 : (w <= 1 ? 1 : w == 2 ? 2 : w == 3 ? 3 : 4);
        if (w < 1 || off < 0 || off + need > stride) return null;
        byte* p = bp + entryOff + off;

        if (native)
        {
            if (nt == 1)
            {
                if (w == 4) return FormatFloat6(Unsafe.ReadUnaligned<float>(p));
                if (w == 8) return FormatFloat6(Unsafe.ReadUnaligned<double>(p));
                return null;
            }
            return ReadUintWidthPtr(p, w).ToString(System.Globalization.CultureInfo.InvariantCulture);
        }

        var pool = snap._pools[gi][fi];
        uint idx = ReadUintWidthPtr(p, w);
        return idx < (uint)pool.Length ? pool[(int)idx] : "";
    }

    #endregion

    /// <summary>Returns the (Geo, Asn, Usage) pool indices for a row id; default when rowId is out of range.</summary>
    public (uint Geo, uint Asn, uint Usage) LookupIds(uint rowId)
    {
        var snap = RequireSnapshot();
        if (rowId >= (uint)snap._rowCount) return default;

        var span = snap._data.Span;
        long rOff = snap._offIPRow + (long)rowId * snap._ipRowSize;

        uint geoId = ReadUintWidth(span, (int)(rOff + snap._rowGeoOffset), snap._rowGeoWidth);
        uint asnId = snap._rowAsnWidth > 0 ? ReadUintWidth(span, (int)(rOff + snap._rowAsnOffset), snap._rowAsnWidth) : 0;
        uint usageId = snap._rowUsageWidth > 0 ? ReadUintWidth(span, (int)(rOff + snap._rowUsageOffset), snap._rowUsageWidth) : 0;
        GC.KeepAlive(snap);

        return (geoId, asnId, usageId);
    }

    /// <summary>Resolves an IP string, materializing only the requested fields. Returns null on miss; throws QzdbException(InvalidIp) on malformed input.</summary>
    public GeoInfo? FindFields(string ipStr, string[]? fields) => FindFields(ipStr.AsSpan(), fields);

    /// <summary>Resolves an IP span, materializing only the requested fields. Returns null on miss; throws QzdbException(InvalidIp) on malformed input.</summary>
    public GeoInfo? FindFields(ReadOnlySpan<char> ipSpan, string[]? fields)
    {
        var snap = RequireSnapshot();
        if (ipSpan.IsEmpty || !TryParseIp(ipSpan, out var v4, out var v6High, out var v6Low, out var isV4))
            throw new QzdbException(ErrorCode.InvalidIp, $"Invalid IP address: '{ipSpan.ToString()}'");

        uint rowId = isV4 ? TrieWalkV4(snap, v4) : TrieWalkV6(snap, v6High, v6Low);
        if (rowId == 0) return null;

        if (fields == null || fields.Length == 0)
            return ResolveRowId(snap, rowId);

        return ResolveRowIdFields(snap, rowId, fields);
    }

    /// <summary>Batch query over IP strings; each result carries its three-state semantics.</summary>
    public BatchResult[] FindBatch(string[] ipStrs)
    {
        ArgumentNullException.ThrowIfNull(ipStrs);
        var snap = RequireSnapshot();
        var results = new BatchResult[ipStrs.Length];
        if (ipStrs.Length == 0) return results;

        unsafe
        {
            if (snap._dataPtr != null)
                FindBatchCore(snap, snap._dataPtr, ipStrs, results, null);
            else
            {
                fixed (byte* bp = snap._data.Span)
                    FindBatchCore(snap, bp, ipStrs, results, null);
            }
        }
        GC.KeepAlive(snap);
        return results;
    }

    /// <summary>Batch query over IP strings; alias for FindBatch.</summary>
    public BatchResult[] LookupBatch(string[] ipStrs) => FindBatch(ipStrs);

    /// <summary>Batch query over an enumerable of IP strings; alias for FindBatch.</summary>
    public BatchResult[] LookupBatch(IEnumerable<string> ipStrs) => FindBatch(ipStrs);

    /// <summary>Batch query over an enumerable of IP strings.</summary>
    public BatchResult[] FindBatch(IEnumerable<string> ipStrs)
    {
        ArgumentNullException.ThrowIfNull(ipStrs);
        if (ipStrs is string[] arr) return FindBatch(arr);
        if (ipStrs is ICollection<string> col)
        {
            var copy = new string[col.Count];
            col.CopyTo(copy, 0);
            return FindBatch(copy);
        }
        return FindBatch(ipStrs.ToArray());
    }

    /// <summary>Batch query over IP strings, resolving only the given fields.</summary>
    public BatchResult[] FindBatchFields(string[] ipStrs, string[]? fields)
    {
        ArgumentNullException.ThrowIfNull(ipStrs);
        if (fields == null || fields.Length == 0) return FindBatch(ipStrs);

        var snap = RequireSnapshot();
        var results = new BatchResult[ipStrs.Length];
        if (ipStrs.Length == 0) return results;

        unsafe
        {
            if (snap._dataPtr != null)
                FindBatchCore(snap, snap._dataPtr, ipStrs, results, fields);
            else
            {
                fixed (byte* bp = snap._data.Span)
                    FindBatchCore(snap, bp, ipStrs, results, fields);
            }
        }
        GC.KeepAlive(snap);
        return results;
    }

    /// <summary>Batch query over enumerables of IP strings and fields.</summary>
    public BatchResult[] FindBatchFields(IEnumerable<string> ipStrs, IEnumerable<string>? fields)
    {
        ArgumentNullException.ThrowIfNull(ipStrs);
        string[] ipArr;
        if (ipStrs is string[] a) ipArr = a;
        else if (ipStrs is ICollection<string> col) { ipArr = new string[col.Count]; col.CopyTo(ipArr, 0); }
        else ipArr = ipStrs.ToArray();
        string[]? fieldArr = fields is null ? null : (fields is string[] fa ? fa : fields.ToArray());
        return FindBatchFields(ipArr, fieldArr);
    }

    /// <summary>Lazily streams batch results for an enumerable of IP strings.</summary>
    public IEnumerable<BatchResult> FindStream(IEnumerable<string> ipStrs)
    {
        ArgumentNullException.ThrowIfNull(ipStrs);
        return FindStreamCore(ipStrs);
    }

    private IEnumerable<BatchResult> FindStreamCore(IEnumerable<string> ipStrs)
    {
        foreach (var ip in ipStrs) yield return FindResult(ip);
    }

    private struct ErrQuad
    {
        public QzdbException? E0, E1, E2, E3;
        public QzdbException? this[int index]
        {
            [MethodImpl(MethodImplOptions.AggressiveInlining)]
            get => index switch { 0 => E0, 1 => E1, 2 => E2, 3 => E3, _ => null };
            [MethodImpl(MethodImplOptions.AggressiveInlining)]
            set { switch (index) { case 0: E0 = value; break; case 1: E1 = value; break; case 2: E2 = value; break; case 3: E3 = value; break; } }
        }
    }

    private static unsafe void FindBatchCore(Snapshot snap, byte* bp, string[] ipStrs, BatchResult[] results, string[]? fields)
    {
        int total = ipStrs.Length;
        const int BatchW = 4;

        uint* v4s = stackalloc uint[BatchW];
        ulong* v6Hi = stackalloc ulong[BatchW];
        ulong* v6Lo = stackalloc ulong[BatchW];
        uint* rowIds = stackalloc uint[BatchW];
        bool* isV4 = stackalloc bool[BatchW];
        bool* isV6 = stackalloc bool[BatchW];
        bool* active = stackalloc bool[BatchW];
        ErrQuad errs = default;

        // 连续同 rowId 快路：日志/WAF/CDN 流量按 /24 聚集，相邻 IP 常共享同一
        // IPRow。GeoInfo 是不可变对象，可安全在批内复用，跳过 IPRow 读取与
        // 解码缓存哈希探查（命中时零分配）。
        uint lastRowId = 0;
        GeoInfo? lastInfo = null;

        for (int baseIdx = 0; baseIdx < total; baseIdx += BatchW)
        {
            int chunk = Math.Min(BatchW, total - baseIdx);

            for (int j = 0; j < chunk; j++)
            {
                v4s[j] = 0;
                v6Hi[j] = 0;
                v6Lo[j] = 0;
                rowIds[j] = 0;
                isV4[j] = false;
                isV6[j] = false;
                active[j] = false;
                errs[j] = null;
            }

            // Stage 1: Fast parse all IPs in chunk (zero heap allocations)
            for (int j = 0; j < chunk; j++)
            {
                string ip = ipStrs[baseIdx + j];
                if (string.IsNullOrEmpty(ip) || !TryParseIp(ip.AsSpan(), out var v4, out var hi, out var lo, out var v4Flag))
                {
                    errs[j] = new QzdbException(ErrorCode.InvalidIp, $"Invalid IP address: '{ip}'");
                }
                else if (v4Flag)
                {
                    isV4[j] = true;
                    v4s[j] = v4;
                    active[j] = true;
                }
                else
                {
                    isV6[j] = true;
                    v6Hi[j] = hi;
                    v6Lo[j] = lo;
                }
            }

            // Stage 2 & 3: Interleaved IPv4 trie walk
            if (snap._hasV4 && snap._offV4Jump > 0)
            {
                try
                {
                    TrieWalkV4Batch(snap, bp, v4s, rowIds, active, chunk);
                }
                catch (Exception ex)
                {
                    for (int j = 0; j < chunk; j++)
                    {
                        if (isV4[j] && errs[j] == null)
                        {
                            errs[j] = new QzdbException(ErrorCode.Corrupted, "Corrupted database payload during IPv4 batch trie walk", ex);
                        }
                    }
                }
            }

            // Stage 4: Process IPv6
            if (snap._hasV6 && snap._offV6Jump > 0)
            {
                for (int j = 0; j < chunk; j++)
                {
                    if (isV6[j] && errs[j] == null)
                    {
                        try
                        {
                            rowIds[j] = TrieWalkV6Core(snap, bp, v6Hi[j], v6Lo[j]);
                        }
                        catch (QzdbException e)
                        {
                            errs[j] = e;
                        }
                        catch (Exception ex)
                        {
                            errs[j] = new QzdbException(ErrorCode.Corrupted, "Corrupted database payload during IPv6 trie walk", ex);
                        }
                    }
                }
            }

            // Stage 5: Resolve results
            for (int j = 0; j < chunk; j++)
            {
                string ip = ipStrs[baseIdx + j];
                if (errs[j] != null)
                {
                    results[baseIdx + j] = new BatchResult(null, errs[j], ip);
                }
                else if (rowIds[j] == 0)
                {
                    lastRowId = 0;
                    lastInfo = null;
                    results[baseIdx + j] = new BatchResult(null, null, ip);
                }
                else
                {
                    try
                    {
                        GeoInfo? info;
                        if (rowIds[j] == lastRowId)
                        {
                            info = lastInfo; // 连续同 rowId：直接复用不可变对象
                        }
                        else
                        {
                            info = fields == null || fields.Length == 0
                                ? ResolveRowId(snap, bp, rowIds[j])
                                : ResolveRowIdFields(snap, bp, rowIds[j], fields);
                            lastRowId = rowIds[j];
                            lastInfo = info;
                        }
                        results[baseIdx + j] = new BatchResult(info, null, ip);
                    }
                    catch (QzdbException e)
                    {
                        results[baseIdx + j] = new BatchResult(null, e, ip);
                    }
                    catch (Exception ex)
                    {
                        results[baseIdx + j] = new BatchResult(null, new QzdbException(ErrorCode.Corrupted, "Corrupted database payload during row resolution", ex), ip);
                    }
                }
            }
        }
    }

    private static unsafe void TrieWalkV4Batch(Snapshot snap, byte* bp, uint* ips, uint* rowIds, bool* active, int chunk)
    {
        if (snap._offV4Jump + 65536L * 4 > snap._dataLen)
        {
            for (int j = 0; j < chunk; j++) { rowIds[j] = 0; active[j] = false; }
            return;
        }
        uint* jump = (uint*)(bp + snap._offV4Jump);
        uint* idx = stackalloc uint[4];
        uint* suffix = stackalloc uint[4];

        for (int j = 0; j < chunk; j++)
        {
            if (!active[j]) continue;
            uint hi16 = (ips[j] >> 16) & 0xFFFF;
            uint ptr = Unsafe.ReadUnaligned<uint>(jump + hi16);
            if (ptr == 0)
            {
                rowIds[j] = 0;
                active[j] = false;
            }
            else if ((ptr & Sentinel) != 0)
            {
                rowIds[j] = ptr & SentinelMask31;
                active[j] = false;
            }
            else
            {
                idx[j] = ptr;
                suffix[j] = (ips[j] & 0xFFFF) << 16;
            }
        }

        byte* nodes = bp + snap._offV4Nodes;
        if (snap._v4Node24)
        {
            byte* nodesEnd = nodes + (long)snap._v4NodeCount * 6;
            for (int step = 0; step < 16; step++)
            {
                bool anyActive = false;
                for (int j = 0; j < chunk; j++)
                {
                    if (!active[j]) continue;
                    if (idx[j] >= snap._v4NodeCount)
                    {
                        rowIds[j] = 0;
                        active[j] = false;
                        continue;
                    }
                    byte* node = nodes + idx[j] * 6;
                    if (node >= nodesEnd)
                    {
                        rowIds[j] = 0;
                        active[j] = false;
                        continue;
                    }
                    int off = ((suffix[j] >> 31) & 1) == 0 ? 0 : 3;
                    uint child = (uint)(node[off] | (node[off + 1] << 8) | (node[off + 2] << 16));
                    if ((child & 0x800000) != 0)
                    {
                        rowIds[j] = child & SentinelMask24;
                        active[j] = false;
                        continue;
                    }
                    if (child == 0)
                    {
                        rowIds[j] = 0;
                        active[j] = false;
                        continue;
                    }
                    idx[j] = child;
                    suffix[j] <<= 1;
                    anyActive = true;
                }
                if (!anyActive) break;
            }
        }
        else
        {
            uint* nodesEnd = (uint*)(nodes + (long)snap._v4NodeCount * 8);
            for (int step = 0; step < 16; step++)
            {
                bool anyActive = false;
                for (int j = 0; j < chunk; j++)
                {
                    if (!active[j]) continue;
                    if (idx[j] >= snap._v4NodeCount)
                    {
                        rowIds[j] = 0;
                        active[j] = false;
                        continue;
                    }
                    uint* node = (uint*)(nodes + idx[j] * 8);
                    if (node >= nodesEnd)
                    {
                        rowIds[j] = 0;
                        active[j] = false;
                        continue;
                    }
                    uint bit = (suffix[j] >> 31) & 1;
                    uint child = Unsafe.ReadUnaligned<uint>(node + bit);
                    if ((child & Sentinel) != 0)
                    {
                        rowIds[j] = child & SentinelMask31;
                        active[j] = false;
                        continue;
                    }
                    if (child == 0)
                    {
                        rowIds[j] = 0;
                        active[j] = false;
                        continue;
                    }
                    idx[j] = child;
                    suffix[j] <<= 1;
                    anyActive = true;
                }
                if (!anyActive) break;
            }
        }
    }

    private BatchResult FindResult(string ip)
    {
        try
        {
            var info = Find(ip);
            return new BatchResult(info, null, ip);
        }
        catch (QzdbException e) { return new BatchResult(null, e, ip); }
    }

    #endregion

    #region Unsafe Trie Walk (zero allocation, bypass bounds check)

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe uint TrieWalkV4(Snapshot snap, uint ipInt)
    {
        if (!snap._hasV4 || snap._offV4Jump <= 0) return 0;
        if (snap._dataPtr != null)
        {
            uint r = TrieWalkV4Core(snap, snap._dataPtr, ipInt);
            GC.KeepAlive(snap); // 裸指针遍历期间保活 mmap 属主（见 MmapManager 终结器）
            return r;
        }
        fixed (byte* bp = snap._data.Span) return TrieWalkV4Core(snap, bp, ipInt);
    }

    private static unsafe uint TrieWalkV4Core(Snapshot snap, byte* bp, uint ipInt)
    {
        {
            // ReadUnaligned<uint>: u32 解引用一律走非对齐安全读——格式对齐是构建方
            // 约定而非加载期校验项,敌意文件可给出未对齐分区偏移;JIT 仍发射单条 mov。
            uint* jump = (uint*)(bp + snap._offV4Jump);
            uint hi16 = (ipInt >> 16) & 0xFFFF;
            uint ptr = Unsafe.ReadUnaligned<uint>(jump + hi16);

            if (ptr == 0) return 0;
            if ((ptr & Sentinel) != 0) return ptr & SentinelMask31;

            uint idx = ptr;
            uint suffix = (ipInt & 0xFFFF) << 16;
            byte* nodes = bp + snap._offV4Nodes;

            if (snap._v4Node24)
            {
                byte* nodesEnd = nodes + (long)snap._v4NodeCount * 6;
                for (int step = 0; step < 16; step++)
                {
                    // Validate the table index before pointer arithmetic. A malformed
                    // database can otherwise make idx * 6 wrap and escape the mapped
                    // section before the end-pointer check runs.
                    if (idx >= snap._v4NodeCount) return 0;
                    byte* node = nodes + idx * 6;
                    if (node >= nodesEnd) return 0;
                    int off = ((suffix >> 31) & 1) == 0 ? 0 : 3;
                    uint child = (uint)(node[off] | (node[off + 1] << 8) | (node[off + 2] << 16));
                    if ((child & 0x800000) != 0) return child & SentinelMask24;
                    if (child == 0) return 0;
                    idx = child;
                    suffix <<= 1;
                }
            }
            else
            {
                uint* nodesEnd = (uint*)(nodes + (long)snap._v4NodeCount * 8);
                for (int step = 0; step < 16; step++)
                {
                    if (idx >= snap._v4NodeCount) return 0;
                    uint* node = (uint*)(nodes + idx * 8);
                    if (node >= nodesEnd) return 0;
                    uint bit = (suffix >> 31) & 1;
                    uint child = Unsafe.ReadUnaligned<uint>(node + bit);
                    if ((child & Sentinel) != 0) return child & SentinelMask31;
                    if (child == 0) return 0;
                    idx = child;
                    suffix <<= 1;
                }
            }
        }
        return 0;
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe uint TrieWalkV6(Snapshot snap, ulong ipHigh, ulong ipLow)
    {
        if (!snap._hasV6 || snap._offV6Jump <= 0) return 0;
        if (snap._dataPtr != null)
        {
            uint r = TrieWalkV6Core(snap, snap._dataPtr, ipHigh, ipLow);
            GC.KeepAlive(snap);
            return r;
        }
        fixed (byte* bp = snap._data.Span) return TrieWalkV6Core(snap, bp, ipHigh, ipLow);
    }

    private static unsafe uint TrieWalkV6Core(Snapshot snap, byte* bp, ulong ipHigh, ulong ipLow)
    {
        {
            int jumpBits = snap._v6JumpBits;
            uint idxJump = (uint)(ipHigh >> (64 - jumpBits));
            uint* jump = (uint*)(bp + snap._offV6Jump);
            uint ptr = Unsafe.ReadUnaligned<uint>(jump + idxJump);

            if (ptr == 0) return 0;
            if ((ptr & Sentinel) != 0) return ptr & SentinelMask31;

            uint idx = ptr;
            byte* nodes = bp + snap._offV6Nodes;

            if (snap._v6Node24)
            {
                byte* nodesEnd = nodes + (long)snap._v6NodeCount * 6;
                for (int depth = jumpBits; depth < 128; depth++)
                {
                    if (idx >= snap._v6NodeCount) return 0;
                    uint bit2 = depth <= 63 ? (uint)((ipHigh >> (63 - depth)) & 1) : (uint)((ipLow >> (127 - depth)) & 1);
                    byte* node = nodes + idx * 6;
                    if (node >= nodesEnd) return 0;
                    int off = bit2 == 0 ? 0 : 3;
                    uint child = (uint)(node[off] | (node[off + 1] << 8) | (node[off + 2] << 16));
                    if ((child & 0x800000) != 0) return child & SentinelMask24;
                    if (child == 0) return 0;
                    idx = child;
                }
            }
            else
            {
                uint* nodesEnd = (uint*)(nodes + (long)snap._v6NodeCount * 8);
                for (int depth = jumpBits; depth < 128; depth++)
                {
                    if (idx >= snap._v6NodeCount) return 0;
                    uint bit = depth <= 63 ? (uint)((ipHigh >> (63 - depth)) & 1) : (uint)((ipLow >> (127 - depth)) & 1);
                    uint* node = (uint*)(nodes + idx * 8);
                    if (node >= nodesEnd) return 0;
                    uint child = Unsafe.ReadUnaligned<uint>(node + bit);
                    if ((child & Sentinel) != 0) return child & SentinelMask31;
                    if (child == 0) return 0;
                    idx = child;
                }
            }
        }
        return 0;
    }

    #endregion

    #region CIDR (prefix-length reconstruction + RFC 5952 formatting)

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe int TrieWalkV4PrefixLen(Snapshot snap, uint ipInt)
    {
        if (!snap._hasV4 || snap._offV4Jump <= 0) return -1;
        if (snap._dataPtr != null)
        {
            int r = TrieWalkV4PrefixLenCore(snap, snap._dataPtr, ipInt);
            GC.KeepAlive(snap);
            return r;
        }
        fixed (byte* bp = snap._data.Span) return TrieWalkV4PrefixLenCore(snap, bp, ipInt);
    }

    private static unsafe int TrieWalkV4PrefixLenCore(Snapshot snap, byte* bp, uint ipInt)
    {
        uint* jump = (uint*)(bp + snap._offV4Jump);
        uint hi16 = (ipInt >> 16) & 0xFFFF;
        uint ptr = Unsafe.ReadUnaligned<uint>(jump + hi16);
        if (ptr == 0) return -1;
        if ((ptr & Sentinel) != 0) return WalkV4Depth(snap, bp, ipInt, 0, 0, 16);
        return WalkV4Depth(snap, bp, ipInt, ptr & SentinelMask31, 16, 32);
    }

    private static unsafe int WalkV4Depth(Snapshot snap, byte* bp, uint ipInt, uint startIdx, int startDepth, int maxDepth)
    {
        if (startDepth >= maxDepth) return -1;
        uint idx = startIdx;
        byte* nodes = bp + snap._offV4Nodes;

        if (snap._v4Node24)
        {
            byte* nodesEnd = nodes + (long)snap._v4NodeCount * 6;
            for (int depth = startDepth; depth < maxDepth; depth++)
            {
                if (idx >= snap._v4NodeCount) return -1;
                uint bit = (ipInt >> (31 - depth)) & 1;
                byte* node = nodes + idx * 6;
                if (node >= nodesEnd) return -1;
                int off = bit == 0 ? 0 : 3;
                uint child = (uint)(node[off] | (node[off + 1] << 8) | (node[off + 2] << 16));
                if ((child & 0x800000) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        }
        else
        {
            uint* nodesEnd = (uint*)(nodes + (long)snap._v4NodeCount * 8);
            for (int depth = startDepth; depth < maxDepth; depth++)
            {
                if (idx >= snap._v4NodeCount) return -1;
                uint bit = (ipInt >> (31 - depth)) & 1;
                uint* node = (uint*)(nodes + idx * 8);
                if (node >= nodesEnd) return -1;
                uint child = Unsafe.ReadUnaligned<uint>(node + bit);
                if ((child & Sentinel) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        }
        return -1;
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe int TrieWalkV6PrefixLen(Snapshot snap, ulong ipHigh, ulong ipLow)
    {
        if (!snap._hasV6 || snap._offV6Jump <= 0) return -1;
        if (snap._dataPtr != null)
        {
            int r = TrieWalkV6PrefixLenCore(snap, snap._dataPtr, ipHigh, ipLow);
            GC.KeepAlive(snap);
            return r;
        }
        fixed (byte* bp = snap._data.Span) return TrieWalkV6PrefixLenCore(snap, bp, ipHigh, ipLow);
    }

    private static unsafe int TrieWalkV6PrefixLenCore(Snapshot snap, byte* bp, ulong ipHigh, ulong ipLow)
    {
        int jumpBits = snap._v6JumpBits;
        uint idxJump = (uint)(ipHigh >> (64 - jumpBits));
        uint* jump = (uint*)(bp + snap._offV6Jump);
        uint ptr = Unsafe.ReadUnaligned<uint>(jump + idxJump);
        if (ptr == 0) return -1;
        if ((ptr & Sentinel) != 0) return WalkV6Depth(snap, bp, ipHigh, ipLow, 0, 0, jumpBits);
        return WalkV6Depth(snap, bp, ipHigh, ipLow, ptr & SentinelMask31, jumpBits, 128);
    }

    private static unsafe int WalkV6Depth(Snapshot snap, byte* bp, ulong ipHigh, ulong ipLow, uint startIdx, int startDepth, int maxDepth)
    {
        if (startDepth >= maxDepth) return -1;
        uint idx = startIdx;
        byte* nodes = bp + snap._offV6Nodes;

        if (snap._v6Node24)
        {
            byte* nodesEnd = nodes + (long)snap._v6NodeCount * 6;
            for (int depth = startDepth; depth < maxDepth; depth++)
            {
                if (idx >= snap._v6NodeCount) return -1;
                uint bit = depth <= 63 ? (uint)((ipHigh >> (63 - depth)) & 1) : (uint)((ipLow >> (127 - depth)) & 1);
                byte* node = nodes + idx * 6;
                if (node >= nodesEnd) return -1;
                int off = bit == 0 ? 0 : 3;
                uint child = (uint)(node[off] | (node[off + 1] << 8) | (node[off + 2] << 16));
                if ((child & 0x800000) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        }
        else
        {
            uint* nodesEnd = (uint*)(nodes + (long)snap._v6NodeCount * 8);
            for (int depth = startDepth; depth < maxDepth; depth++)
            {
                if (idx >= snap._v6NodeCount) return -1;
                uint bit = depth <= 63 ? (uint)((ipHigh >> (63 - depth)) & 1) : (uint)((ipLow >> (127 - depth)) & 1);
                uint* node = (uint*)(nodes + idx * 8);
                if (node >= nodesEnd) return -1;
                uint child = Unsafe.ReadUnaligned<uint>(node + bit);
                if ((child & Sentinel) != 0) return depth + 1;
                if (child == 0) return -1;
                idx = child;
            }
        }
        return -1;
    }

    private static string FormatV4Cidr(uint ip, int prefixLen)
    {
        uint net = prefixLen > 0 ? ip & (0xFFFFFFFFu << (32 - prefixLen)) : 0u;
        return $"{(net >> 24) & 0xFF}.{(net >> 16) & 0xFF}.{(net >> 8) & 0xFF}.{net & 0xFF}/{prefixLen}";
    }

    private static string FormatV6Cidr(ulong ipHigh, ulong ipLow, int prefixLen)
    {
        Span<byte> net = stackalloc byte[16];
        for (int i = 0; i < 8; i++)
        {
            net[i] = (byte)(ipHigh >> (56 - 8 * i));
            net[8 + i] = (byte)(ipLow >> (56 - 8 * i));
        }
        for (int bit = prefixLen; bit < 128; bit++)
            net[bit >> 3] &= (byte)~(1 << (7 - (bit & 7)));

        Span<ushort> g = stackalloc ushort[8];
        for (int i = 0; i < 8; i++)
            g[i] = (ushort)((net[2 * i] << 8) | net[2 * i + 1]);

        int bestStart = -1, bestLen = 0, curStart = -1, curLen = 0;
        for (int i = 0; i < 8; i++)
        {
            if (g[i] == 0)
            {
                if (curStart < 0) { curStart = i; curLen = 1; }
                else curLen++;
            }
            else
            {
                if (curLen > bestLen) { bestStart = curStart; bestLen = curLen; }
                curStart = -1; curLen = 0;
            }
        }
        if (curLen > bestLen) { bestStart = curStart; bestLen = curLen; }

        var sb = new System.Text.StringBuilder(48);
        if (bestLen >= 2)
        {
            for (int i = 0; i < bestStart; i++)
            {
                if (i > 0) sb.Append(':');
                sb.Append(g[i].ToString("x"));
            }
            sb.Append("::");
            for (int i = bestStart + bestLen; i < 8; i++)
            {
                if (i > bestStart + bestLen) sb.Append(':');
                sb.Append(g[i].ToString("x"));
            }
        }
        else
        {
            for (int i = 0; i < 8; i++)
            {
                if (i > 0) sb.Append(':');
                sb.Append(g[i].ToString("x"));
            }
        }
        sb.Append('/');
        sb.Append(prefixLen);
        return sb.ToString();
    }

    #endregion

    #region Resolve

    /// <summary>
    /// 热路径选维：在已固定的数据指针上直接读 IPRow。Snapshot 构造期
    /// ValidateSectionBounds 已校验 _offIPRow + _rowCount * _ipRowSize 落在文件内，
    /// ParseRowSchema 已校验每个字段 foff+width &lt;= stride，因此这里只需一次
    /// rowId &lt; rowCount 判断，不再逐次做 Span 边界检查或 GC.KeepAlive。
    /// </summary>
    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe uint SelectEntryId(Snapshot snap, byte* bp, uint rowId)
    {
        if (bp == null || rowId == 0 || rowId >= (uint)snap._rowCount) return 0;

        byte* row = bp + snap._offIPRow + (long)rowId * snap._ipRowSize;
        uint geoId = ReadUintWidthPtr(row + snap._rowGeoOffset, snap._rowGeoWidth);
        uint asnId = snap._rowAsnWidth > 0
            ? ReadUintWidthPtr(row + snap._rowAsnOffset, snap._rowAsnWidth) : 0;
        uint usageId = snap._rowUsageWidth > 0
            ? ReadUintWidthPtr(row + snap._rowUsageOffset, snap._rowUsageWidth) : 0;

        int gi = snap._groupIndex;
        if ((uint)gi >= (uint)snap._groupDimMasks.Length) return 0;
        int mask = snap._groupDimMasks[gi];
        return (mask & 0x02) != 0 ? asnId : (mask & 0x04) != 0 ? usageId : geoId;
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe uint SelectEntryId(Snapshot snap, uint rowId)
    {
        // 已固定指针版本见下方的 (snap, bp, rowId) 重载。
        if (snap._dataPtr != null)
            return SelectEntryId(snap, snap._dataPtr, rowId);
        fixed (byte* bp = snap._data.Span)
            return SelectEntryId(snap, bp, rowId);
    }

    private static GeoInfo? ResolveRowId(Snapshot snap, uint rowId)
    {
        uint entryId = SelectEntryId(snap, rowId);
        return entryId == 0 ? null : ResolveGeo(snap, entryId);
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe GeoInfo? ResolveRowId(Snapshot snap, byte* bp, uint rowId)
    {
        uint entryId = SelectEntryId(snap, bp, rowId);
        return entryId == 0 ? null : ResolveGeo(snap, entryId);
    }

    private static GeoInfo? ResolveRowIdFields(Snapshot snap, uint rowId, string[] fields)
    {
        uint entryId = SelectEntryId(snap, rowId);
        return entryId == 0 ? null : ResolveGeoFields(snap, entryId, fields);
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe GeoInfo? ResolveRowIdFields(Snapshot snap, byte* bp, uint rowId, string[] fields)
    {
        uint entryId = SelectEntryId(snap, bp, rowId);
        return entryId == 0 ? null : ResolveGeoFields(snap, entryId, fields);
    }

    private static GeoInfo? ResolveGeoFields(Snapshot snap, uint entryId, string[] fields)
    {
        if (entryId == 0) return null;
        if (entryId >= snap._groupEntryCounts[snap._groupIndex]) return null;
        var names = (string[])fields.Clone();

        // API_CONTRACT §3.5: 优先从解码缓存的全字段结果切片（骑缓存，勿绕过）
        var full = ResolveGeo(snap, entryId);
        if (full == null) return null;

        var normMap = snap._normMap;
        var fullValues = full.RawValues;
        var values = new string[names.Length];
        var numFlags = new bool[names.Length];

        for (int i = 0; i < names.Length; i++)
        {
            if (normMap.TryGetValue(GeoInfo.NormalizeKey(names[i]), out int fi)
                && fi >= 0 && fi < fullValues.Length)
            {
                values[i] = fullValues[fi];
                numFlags[i] = snap._numericFlags != null && fi < snap._numericFlags.Length && snap._numericFlags[fi];
            }
            else
            {
                values[i] = "";
            }
        }

        return new GeoInfo(names, values, GeoInfo.BuildNormalizedMap(names), numFlags, takeOwnership: true);
    }

    // Bounded, lock-free per-snapshot cache of resolved GeoInfo keyed by entryId.
    // A complete immutable CacheEntry is published as one reference. This prevents a
    // colliding writer from exposing a key from one result with the value of another.
    //
    // 4 路组相联（GeoCacheWays）：直映射在「条目数 ≫ 16384」的库上会发生结构性冲突
    // ——两个热条目映射到同一槽位时互相逐出，反复 BuildGeo。改为每组 4 路 +
    // 组内轮转替换（_cacheRot），并发安全性不变：读到的一定是完整 key/value 对。
    private static GeoInfo? ResolveGeo(Snapshot snap, uint entryId)
    {
        if (entryId == 0) return null;
        if (entryId >= snap._groupEntryCounts[snap._groupIndex]) return null;

        var cache = snap._cache!;
        int line = (int)(entryId & (uint)(GeoCacheSize - 1)) * GeoCacheWays;

        for (int w = 0; w < GeoCacheWays; w++)
        {
            var cached = Volatile.Read(ref cache[line + w]);
            if (cached != null && cached.Key == entryId)
                return cached.Value;
        }

        var geo = BuildGeo(snap, entryId);
        if (geo != null)
        {
            int w = (int)((uint)snap._cacheRot![line / GeoCacheWays]++ & (uint)(GeoCacheWays - 1));
            Volatile.Write(ref cache[line + w], new Snapshot.CacheEntry(entryId, geo));
        }
        return geo;
    }

    private static GeoInfo? BuildGeo(Snapshot snap, uint entryId)
    {
        int gi = snap._groupIndex;
        if (gi < 0 || gi >= snap._groupFieldCounts.Length) return null;
        int fc = snap._groupFieldCounts[gi];
        long entryOff = snap._groupEntryOffsets[gi] + (long)entryId * snap._groupStrides[gi];

        var span = snap._data.Span;
        if (entryOff < 0 || entryOff + snap._groupStrides[gi] > span.Length) return null;

        var widths = snap._groupFieldWidths[gi];
        var offsets = snap._groupFieldOffsets[gi];
        var natives = snap._groupFieldNative[gi];
        var natTypes = snap._groupFieldNativeType[gi];
        var groupPools = snap._pools[gi];

        var values = new string[fc];
        double?[]? nativeFloats = null;
        for (int fi = 0; fi < fc; fi++)
        {
            int w = widths[fi];
            int fo = (int)(entryOff + offsets[fi]);

            if (natives[fi])
            {
                int nt = natTypes[fi];
                if (nt == 1)
                {
                     int need = w == 4 ? 4 : 8;
                     if (fo < 0 || fo + need > span.Length)
                         throw new QzdbException(ErrorCode.Corrupted, $"Native float out of bounds: fo={fo} need={need} len={span.Length}");
                     ref var r = ref Unsafe.Add(ref MemoryMarshal.GetReference(span), fo);
                     if (w == 4)
                     {
                         values[fi] = FormatFloat6(Unsafe.ReadUnaligned<float>(ref r));
                     }
                     else
                     {
                         double d = Unsafe.ReadUnaligned<double>(ref r);
                         values[fi] = FormatFloat6(d);
                         // 原生旁路：解码时同步保留 double，GetLongitude/Latitude 免二次解析。
                         // NaN/Inf 不入旁路（其字符串形态 "" 的数值语义即 null，两路一致）。
                         if (!double.IsNaN(d) && !double.IsInfinity(d))
                         {
                             (nativeFloats ??= new double?[fc])[fi] = d;
                         }
                     }
                }
                else
                {
                    values[fi] = ReadUintWidth(span, fo, w).ToString();
                }
            }
            else
            {
                uint idx = ReadUintWidth(span, fo, w);
                var pool = groupPools[fi];
                values[fi] = idx < (uint)pool.Length ? pool[(int)idx] : "";
            }
        }

        GC.KeepAlive(snap); // span 读自 mmap，读完前保活属主
        return new GeoInfo(snap._fieldNames, values, snap._normMap, snap._numericFlags, takeOwnership: true, nativeFloats);
    }


    // §10.5 统一契约：整数值无小数点、非整数固定 6 位小数、NaN/Inf 为 ""。
    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static string FormatFloat6(float v)
    {
        return FormatFloat6((double)v);   // float→double 拓宽无损，语义等价
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static string FormatFloat6(double v)
    {
        if (double.IsNaN(v) || double.IsInfinity(v)) return "";
        if (v == Math.Truncate(v))
        {
            // cast 到 long 前必须范围保护（|v| < 2^63）：超范围转换在 .NET 是
            // 未指定行为（x64 cvttsd2si 产生 0x8000...）。超范围整数走 F0 定点。
            if (v >= -9223372036854775808.0 && v < 9223372036854775808.0)
                return ((long)v).ToString(System.Globalization.CultureInfo.InvariantCulture);
            return v.ToString("F0", System.Globalization.CultureInfo.InvariantCulture);
        }
        return v.ToString("F6", System.Globalization.CultureInfo.InvariantCulture);
    }

    /// <summary>热路径裸指针读取：调用方必须保证 width ∈ [1,4] 且指针范围已由
    /// 加载期段校验 / 行 schema 校验覆盖（与 ReadUintWidth 同一契约）。</summary>
    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static unsafe uint ReadUintWidthPtr(byte* p, int width)
    {
        return width switch
        {
            <= 1 => *p,
            2 => Unsafe.ReadUnaligned<ushort>(p),
            3 => (uint)(p[0] | (p[1] << 8) | (p[2] << 16)),
            _ => Unsafe.ReadUnaligned<uint>(p)
        };
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static uint ReadUintWidth(ReadOnlySpan<byte> s, int off, int width)
    {
        int need = width switch { <= 1 => 1, 2 => 2, 3 => 3, _ => 4 };
        if (off < 0 || off + need > s.Length)
            throw new QzdbException(ErrorCode.Corrupted, $"ReadUintWidth out of bounds: off={off} width={width} len={s.Length}");
        return width switch
        {
            <= 1 => s[off],
            2 => BinaryPrimitives.ReadUInt16LittleEndian(s[off..]),
            3 => (uint)(s[off] | (s[off + 1] << 8) | (s[off + 2] << 16)),
            _ => BinaryPrimitives.ReadUInt32LittleEndian(s[off..])
        };
    }

    #endregion

    #region IPv4-mapped detection

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static bool IsV4Mapped(ReadOnlySpan<byte> b) =>
        b.Length >= 16 &&
        b[10] == 0xFF && b[11] == 0xFF &&
        b[0] == 0 && b[1] == 0 && b[2] == 0 && b[3] == 0 &&
        b[4] == 0 && b[5] == 0 && b[6] == 0 && b[7] == 0 &&
        b[8] == 0 && b[9] == 0;

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static uint V4FromMapped(ReadOnlySpan<byte> b) =>
        (uint)((b[12] << 24) | (b[13] << 16) | (b[14] << 8) | b[15]);

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static (ulong hi, ulong lo) V6FromBytes(ReadOnlySpan<byte> b) =>
        (BinaryPrimitives.ReadUInt64BigEndian(b), BinaryPrimitives.ReadUInt64BigEndian(b[8..]));

    #endregion

    #region IP Parsing (zero-alloc for IPv4, minimal for IPv6)

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    private static bool TryParseIp(ReadOnlySpan<char> s, out uint v4, out ulong v6High, out ulong v6Low, out bool isV4)
    {
        v4 = 0; v6High = 0; v6Low = 0; isV4 = false;
        if (s.IsEmpty || s.Length > 45) return false;

        if (TryParseV4(s, out v4, out bool hasColon))
        {
            isV4 = true;
            return true;
        }
        if (hasColon)
        {
            var r = TryParseV6(s);
            if (!r.Valid) return false;
            if (r.IsMappedV4)
            {
                v4 = r.V4;
                isV4 = true;
                return true;
            }
            v6High = r.High;
            v6Low = r.Low;
            return true;
        }
        return false;
    }

    private static ReadOnlySpan<byte> HexLUT =>
    [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9,
        0, 0, 0, 0, 0, 0, 0,
        10, 11, 12, 13, 14, 15,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        10, 11, 12, 13, 14, 15,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0
    ];

    private static bool TryParseV4(ReadOnlySpan<char> s, out uint v4, out bool hasColon)
    {
        // 单趟解析（原实现先整串 Contains(':')，再按段二次回扫数字；热路径 ~2x）。
        // 语义与原实现逐一等价：严格 4 段十进制、每段 1~3 位、禁前导零、<=255；
        // 失败时 hasColon == s.Contains(':')，成功时 hasColon == false。
        v4 = 0;
        hasColon = false;
        int n = s.Length;
        if (n == 0) return false;
        if (n > 15) { hasColon = s.Contains(':'); return false; }
        uint result = 0;
        int val = 0, dots = 0, digits = 0;
        bool leadingZero = false;
        for (int i = 0; i < n; i++)
        {
            char c = s[i];
            uint d = (uint)(c - '0');
            if (d <= 9)
            {
                if (leadingZero || ++digits > 3) { hasColon = s[i..].Contains(':'); return false; }
                if (digits == 1) leadingZero = d == 0;
                val = val * 10 + (int)d;
            }
            else if (c == '.')
            {
                if (digits == 0 || val > 255 || ++dots > 3) { hasColon = s[i..].Contains(':'); return false; }
                result = (result << 8) | (uint)val;
                val = 0; digits = 0; leadingZero = false;
            }
            else
            {
                hasColon = c == ':' || s[i..].Contains(':');
                return false;
            }
        }
        if (digits == 0 || val > 255 || dots != 3) return false;
        v4 = (result << 8) | (uint)val;
        return true;
    }

    private struct V6Result
    {
        public bool Valid;
        public bool IsMappedV4;
        public uint V4;
        public ulong High;
        public ulong Low;
    }

    private static V6Result TryParseV6(ReadOnlySpan<char> s)
    {
        // 单趟解析：按 ':' 切段、记录 "::" 位置，直接写入 8 个 16 位组。
        // 原实现每段 Contains('.')、整串 Contains('%') + 两次 IndexOf("::") + 左右两侧
        // 分别解析再拼 16 字节，热路径开销以固定调用成本为主。接受/拒绝集合与原实现逐一等价
        // （差分校验见审查记录）：禁 zone id（'%'）、最多一个 "::"、禁单冒号开头/结尾、
        // 组 1~4 位十六进制、内嵌 IPv4 只能是最后一段且走严格 TryParseV4。
        V6Result r = default;
        int n = s.Length;
        if (n < 2 || n > 45) return r;

        Span<ushort> g = stackalloc ushort[8];
        int count = 0, dc = -1, i = 0;
        uint v4Int = 0;
        bool hasV4 = false;
        var lut = HexLUT;

        if (s[0] == ':')
        {
            if (s[1] != ':') return r;
            dc = 0;
            i = 2;
        }
        while (i < n)
        {
            int start = i;
            uint val = 0;
            while (i < n)
            {
                char c = s[i];
                if (c >= 128) break;
                byte h = lut[c];
                if (h == 0 && c != '0') break;
                val = (val << 4) | h;
                i++;
            }
            int len = i - start;
            if (i < n && s[i] == '.')
            {
                // 内嵌 IPv4：必须延伸到串尾（其后再有 ':' 时 TryParseV4 失败），且前面至多 6 组。
                if (count > 6 || !TryParseV4(s[start..], out v4Int, out _)) return r;
                hasV4 = true;
                break;
            }
            if (len == 0 || len > 4 || count >= 8) return r;
            g[count++] = (ushort)val;
            if (i == n) break;
            if (s[i] != ':') return r;
            i++;
            if (i < n && s[i] == ':')
            {
                if (dc >= 0) return r;
                dc = count;
                i++;
            }
            else if (i == n) return r; // 单冒号结尾
        }

        int v4Slots = hasV4 ? 2 : 0;
        if (dc >= 0) { if (count + v4Slots >= 8) return r; }
        else if (count + v4Slots != 8) return r;

        // 展开：dc 之前的组原位，dc 之后的组移到尾部（IPv4 两组之前）。
        Span<ushort> w = stackalloc ushort[8];
        w.Clear();
        int head = dc >= 0 ? dc : count;
        for (int k = 0; k < head; k++) w[k] = g[k];
        int tail = count - head;
        int tailStart = 8 - v4Slots - tail;
        for (int k = 0; k < tail; k++) w[tailStart + k] = g[head + k];
        if (hasV4) { w[6] = (ushort)(v4Int >> 16); w[7] = (ushort)v4Int; }

        if (w[0] == 0 && w[1] == 0 && w[2] == 0 && w[3] == 0 && w[4] == 0 && w[5] == 0xFFFF)
        {
            r.IsMappedV4 = true;
            r.V4 = ((uint)w[6] << 16) | w[7];
            r.Valid = true;
            return r;
        }

        r.High = ((ulong)w[0] << 48) | ((ulong)w[1] << 32) | ((ulong)w[2] << 16) | w[3];
        r.Low = ((ulong)w[4] << 48) | ((ulong)w[5] << 32) | ((ulong)w[6] << 16) | w[7];
        r.Valid = true;
        return r;
    }

    #endregion

    #region CRC32

    internal static long ComputeCanonicalCrc(Snapshot snap)
    {
        var span = snap._data.Span;
        var crc = new System.IO.Hashing.Crc32();
        crc.Append(span.Slice(0, 16));
        Span<byte> zeros = stackalloc byte[4];
        crc.Append(zeros);
        crc.Append(span.Slice(20));
        GC.KeepAlive(snap);
        return crc.GetCurrentHashAsUInt32();
    }

    #endregion

    #region Public Properties

    /// <summary>Database version string (from Metadata).</summary>
    public string Version => RequireSnapshot()._version;
    /// <summary>Data month of the loaded database (for example "2026-08").</summary>
    public string DataMonth => RequireSnapshot()._dataMonth;
    /// <summary>
    /// Edition name ("std"|"pro"|"asn"|"max"|"ult"), or "" when undeterminable (never invented).
    /// Priority per FORMAT §10.3: groupId/VersionMask → Metadata → unambiguous field count.
    /// Use <see cref="EditionSource"/> to learn which rule fired.
    /// </summary>
    public string Edition => RequireSnapshot()._edition;

    /// <summary>
    /// File-level one-hot edition bitmask (Header offset 6).
    /// bit0=std(1) bit1=asn(2) bit2=pro(4) bit3=max(8) bit4=ult(16).
    /// </summary>
    public int VersionMask => RequireSnapshot()._versionMask;

    /// <summary>How <see cref="Edition"/> was resolved: version_mask | metadata | inferred | unknown.</summary>
    public string EditionSource => RequireSnapshot()._editionSource;

    /// <summary>Where <see cref="FieldNames"/> came from: metadata | edition | synthetic.</summary>
    public string FieldNamesSource => RequireSnapshot()._fieldNamesSource;

    /// <summary>Scope of the loaded database (from Metadata, v2.4).</summary>
    public string Scope => RequireSnapshot()._scope;
    /// <summary>Build date/time string of the loaded database.</summary>
    public string BuildTime => RequireSnapshot()._buildTimeStr;
    /// <summary>Human-readable description of the loaded database.</summary>
    public string Description => RequireSnapshot()._description;
    /// <summary>Canonical CRC32 of the file as an 8-digit lowercase hex string.</summary>
    public string FileHash
    {
        get
        {
            var snapshot = RequireSnapshot();
            return (snapshot._canonicalCrc ?? ComputeCanonicalCrc(snapshot)).ToString("x8");
        }
    }
    /// <summary>Field names of the active group (defensive clone; safe to retain).</summary>
    public string[] FieldNames => (string[])RequireSnapshot()._fieldNames.Clone();
    /// <summary>Number of groups present in the file.</summary>
    public int GroupCount => RequireSnapshot()._actualGroups;
    /// <summary>Number of string pools declared in the file header.</summary>
    public int PoolCount => RequireSnapshot()._poolCount;

    /// <summary>Returns true when the active group contains a field with the given (normalized) name.</summary>
    public bool HasField(string name) => RequireSnapshot()._normMap.ContainsKey(GeoInfo.NormalizeKey(name));
    /// <summary>Recomputes and compares the canonical CRC32; returns true when it matches the stored value.</summary>
    public bool VerifyCrc()
    {
        var s = RequireSnapshot();
        return ComputeCanonicalCrc(s) == s._storedCrc;
    }

    /// <summary>Alias of <see cref="VerifyCrc"/> (legacy casing).</summary>
    public bool VerifyCRC() => VerifyCrc();

    /// <summary>
    /// Actively touches index pages (IPv4/IPv6 Jump Tables and Trie Nodes) to eliminate cold page fault latency spikes on first queries.
    /// Safe to call concurrently or repeatedly.
    /// </summary>
    public void Warmup() => TryGetSnapshot()?.Warmup();

    #endregion

    #region Lifecycle

    private long _reloadEpoch;
    /// <summary>已成功发布的最新 reload 序号（仅在 _lifecycleGate 内读写）。</summary>
    private long _publishedEpoch;

    // 退役快照不再主动释放（历史版本曾有一代隔离 _retiring 环）：
    // 查询线程经 RequireSnapshot() 拿到的 Snapshot 引用会 root 在其调用栈上，
    // GC 可达性即硬保证——Snapshot 不可达 ⇒ SafeMemoryMappedViewHandle 终结器
    // 才会 unmap，绝不与裸指针遍历竞态（与 Go finalizer / Rust Arc 同模型）。
    // 代价是 Windows 上旧文件的替换要等 GC（通常毫秒级）；需要确定性释放的
    // 调用方请在 Dispose() 后（无并发查询契约）执行。

    /// <summary>Atomically swap in a freshly loaded snapshot from <paramref name="path"/> (CRC always enforced, latest-wins strategy).</summary>
    public void Reload(string path)
    {
        ArgumentException.ThrowIfNullOrEmpty(path);
        long epoch = Interlocked.Increment(ref _reloadEpoch);
        int groupIndex = RequireSnapshot()._groupIndex;
        var snap = LoadPath(path, groupIndex, verifyCrc: true);
        snap.Warmup();
        PublishSnapshot(snap, epoch);
    }

    /// <summary>Atomically swap in a freshly loaded snapshot from <paramref name="buffer"/> (CRC always enforced, latest-wins strategy).</summary>
    public void ReloadBuffer(byte[] buffer)
    {
        ArgumentNullException.ThrowIfNull(buffer);
        long epoch = Interlocked.Increment(ref _reloadEpoch);
        int groupIndex = RequireSnapshot()._groupIndex;
        var snap = Snapshot.FromBuffer(buffer, groupIndex, verifyCrc: true);
        snap.Warmup();
        PublishSnapshot(snap, epoch);
    }

    /// <summary>Releases the reader's snapshot and mmap resources; further queries throw ObjectDisposedException.</summary>
    public void Dispose()
    {
        lock (_lifecycleGate)
        {
            if (Interlocked.Exchange(ref _lifecycleState, 1) != 0) return;
            // Clear _activeSnapshot atomically; do NOT synchronously unmap _dataOwner here.
            // Any in-flight query thread that already read _activeSnapshot onto its stack
            // keeps Snapshot (and MmapManager) rooted until GC.KeepAlive(snap) completes,
            // after which MmapManager's finalizer safely releases the mapping — eliminating
            // AccessViolation races when Dispose() or QzdbRegistry swap runs concurrently.
            Interlocked.Exchange(ref _activeSnapshot, null);
        }
    }

    private void PublishSnapshot(Snapshot snapshot, long epoch = 0)
    {
        lock (_lifecycleGate)
        {
            if (Volatile.Read(ref _lifecycleState) != 0)
            {
                snapshot.DisposeOwner(); // never published; nothing can be reading it yet
                throw new ObjectDisposedException(nameof(QzdbReader));
            }
            // latest-wins 只针对【已成功发布】的更新 reload：此前用 _reloadEpoch（含仍在加载、
            // 乃至随后 CRC 失败的 reload）作比较，导致较早发起、已校验通过的 reload 被静默丢弃、
            // Reload() 却正常返回，读者停留在旧数据上（实测 8/40 次交错复现）。
            if (epoch > 0 && epoch < _publishedEpoch)
            {
                // A newer reload has already been published; discard this stale snapshot.
                snapshot.DisposeOwner(); // this one was never published either — release now
                return;
            }
            if (epoch > 0) _publishedEpoch = epoch;
            // 旧快照仅被换下；其 mmap 的释放由 GC 可达性驱动（查询栈 root 住
            // Snapshot 时绝不 unmap——见 _retiring 移除说明）。Reload 风暴下
            // 不可达快照由 GC 稳定回收，无句柄无界累积。
            Interlocked.Exchange(ref _activeSnapshot, snapshot);
        }
    }

    #endregion
}
