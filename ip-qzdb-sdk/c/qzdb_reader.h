#ifndef QZDB_READER_H
#define QZDB_READER_H

#ifdef __cplusplus
extern "C" {
#endif

#include <stdint.h>
#include <stddef.h>
/* 注意：本头文件不依赖 pthread 类型（qzdb_registry_t 为不透明类型），
 * 故不在此引入 <pthread.h>；多线程同步细节仅存在于 qzdb_reader.c 内部。 */

#define QZDB_MAX_FIELDS 64
/* FORMAT §10.5：原生浮点整值定点展开最长 ~309 位（1e308）+ 符号 + NUL，取 512 留余量 */
#define QZDB_VALUE_BUF_SIZE 512
#define QZDB_MAX_TRIE_WALK_STEPS_V4  (32 + 8)  /* IPv4 walk cap = max(32+8,40)=40 */
#define QZDB_MAX_TRIE_WALK_STEPS_V6  (128 + 8) /* IPv6 walk cap = max(128+8,40)=136 */
#define QZDB_SENTINEL 0x80000000u
#define QZDB_SENTINEL_MASK_24 0x7FFFFFu
#define QZDB_SENTINEL_MASK_31 0x7FFFFFFFu

/* ---- Field normalization hash table (O(1) lookup, spec §6.1) ---- */
typedef struct {
    uint32_t hash;          /* FNV-1a of normalized name */
    int      index;         /* index into ctx->field_names */
} qzdb_norm_entry_t;

typedef struct {
    qzdb_norm_entry_t* buckets;
    uint32_t           cap;     /* power of two */
    uint32_t           mask;    /* cap - 1 */
    uint32_t           count;
} qzdb_norm_map_t;

/* Per-snapshot bounded decode cache.
 *
 * LIFETIME CONTRACT (load-bearing — do not weaken):
 *   A cache entry is built to completion *before* it becomes reachable, and is
 *   then immutable and never freed until qzdb_free(). qzdb_find() hands the
 *   caller borrowed pointers into the entry (values_mask bit stays clear, so
 *   qzdb_free_geo_info() will not free them). That borrow is only sound while
 *   nothing can free the strings underneath it — hence: THE CACHE NEVER EVICTS.
 *
 *   Any "evict + free + re-decode" scheme (whether guarded by one global mutex
 *   or by per-slot mutexes) turns every previously returned qzdb_geo_info_t
 *   into a dangling pointer. That is a use-after-free, trivially reproducible
 *   with qzdb_find_batch(), and it is why this cache is fill-only.
 *
 *   When the probe window is exhausted the lookup simply reports a miss and
 *   the caller falls back to get_geo_info(), which returns caller-owned
 *   strings with the proper values_mask bits set. Bounded memory, no eviction.
 *
 *   RELOAD LIFETIME NOTE (N2 / P0-1):
 *   All standard public query entry points — qzdb_find*, qzdb_find_str,
 *   qzdb_find_batch, qzdb_find_each, qzdb_find_*_buf, qzdb_find_fields*,
 *   qzdb_lookup_row_id*, qzdb_lookup_ids, and qzdb_lookup_cidr* — are
 *   concurrent-reload safe (protected by sharded reader_pin/reader_unpin).
 *   Only the zero-copy *_fast family strictly prohibits concurrent reload.
 *
 *   qzdb_reload() / qzdb_reload_buffer() frees the previous snapshot's cache
 *   and string pools once all in-flight pinned queries finish. Borrowed
 *   pointers returned by qzdb_find() / qzdb_find_batch() / qzdb_find_*_buf()
 *   / qzdb_get_field_names() become invalid after a subsequent reload; callers
 *   that retain results across concurrent reloads should use copy-out APIs
 *   (qzdb_find_str / qzdb_find_fields* / qzdb_lookup_cidr*) or copy strings
 *   before a reload can occur (or use qzdb_registry_acquire/release).
 */
typedef struct qzdb_cache_entry {
    uint64_t key;     /* (group << 40) | entry_id */
    char**   values;  /* count 个字段串指针（单块分配：与 pipe/字符串区同一块内存，
                       * geo_cache_entry_destroy 单次 free 整体回收；字符串在快照生命周期内有效） */
    char*    pipe;    /* 预编码的 to_pipe 文本（values 以 '|' 连接），qzdb_find_str 快路径直拷 */
    int      count;
} qzdb_cache_entry_t;

typedef struct {
    uint8_t* data;
    size_t   data_size;
    int      data_is_heap;   /* 1 if data was malloc'd (qzdb_init_buffer), else mmap'd */
    int      data_is_borrowed; /* 1 if data points into caller-owned buffer (qzdb_init_buffer_borrowed): skip free/munmap in qzdb_free */
    void*    numeric_locale; /* private POSIX locale_t handle; opaque in the public ABI */
    int      group_index;

    // Header fields
    uint16_t version_mask;   /* offset 6: one-hot 版本位掩码（档次判定权威来源） */
    uint16_t flags;
    int      has_v4;
    int      has_v6;
    int      v4_node_24;
    int      v6_node_24;
    int      v6_jump_bits;
    int      pool_count;
    int      pool_idx_size;
    int      geo_count;
    int      row_count;
    uint32_t v4_rec_count;
    uint32_t v6_rec_count;
    uint32_t v4_node_count;
    uint32_t v6_node_count;
    int      ip_row_size;
    int      geo_entry_group_count;

    int row_geo_width;
    int row_asn_width;
    int row_usage_width;
    int row_geo_offset;
    int row_asn_offset;
    int row_usage_offset;

    uint64_t off_v4_jump;
    uint64_t off_v4_nodes;
    uint64_t off_v6_jump;
    uint64_t off_v6_nodes;
    /* 段基址指针（data + off_*）：init 已验证节点段整体在界内且
     * get_*_child 入口已挡 node_idx >= node_count，热路径子节点读取
     * 因此可直读基址、免去 safe_read_* 的每次全量边界检查。 */
    const uint8_t* v4_nodes_base;
    const uint8_t* v6_nodes_base;
    /* IPv4 8-bit 步长二级查找表（加载期构建，~209KB@demo，可将 IPv4 查找加速 ~4x）。
     * 默认 auto 模式按 QZDB_V4_L2_MAX_BLOCKS 收紧预算（默认 3072 块 ≈ 3 MB），
     * 避免全球大库膨胀 32 MB 挤占 L3、反而降低离散流量命中率。
     * v4_l2_mode: 0=auto（默认预算）, 1=force on（硬上界 64 MB）, 2=off。 */
    uint32_t* v4_l1;
    uint32_t* v4_l2;
    uint32_t  v4_l2_blocks;
    int       v4_l2_mode;
    uint64_t off_ip_row;
    uint64_t off_geo_entries;
    uint64_t off_pools;
    uint64_t off_meta;
    uint64_t off_row_schema;
    uint64_t off_group_schema;

    // Schema/layout (dynamically sized)
    int      actual_groups;
    int*     group_field_counts;
    uint32_t* group_entry_counts;
    uint16_t* group_dim_masks;
    uint64_t* group_entry_offsets;

    int*     group_strides;
    int**    group_field_widths;
    int**    group_field_offsets;
    int**    group_field_native;
    int**    group_field_native_type;

    uint16_t*  group_ids;              /* GROUP_SCHEMA.groupId：每组 one-hot 掩码 */
    uint32_t** group_pool_section_ids;

    char**** group_pools;
    int**    group_pool_counts;
    int      pools_loaded;
    char*    pool_arena;

    /* 每组字段名表（owned）。field_names 借用当前 group_index 对应的那一行，
     * 因此 qzdb_free 只释放 group_field_names，不重复释放 field_names。 */
    char***  group_field_names;
    const char** group_editions;        /* 静态字符串，无需释放 */
    const char** group_edition_sources;
    const char** group_name_sources;

    char**   field_names;               /* 借用 group_field_names[group_index] */
    int*     float_field_flags;
    int      field_count;
    char*    version_name;
    char*    description;
    char*    edition;
    const char* edition_source;         /* version_mask / metadata / inferred / unknown */
    const char* field_names_source;     /* metadata / edition / synthetic */
    char*    data_month;
    char*    build_time_str;
    char*    scope;      /* Metadata TLV type=6（v2.4 权威；无条目 ""，FORMAT §8.2） */
    int      build_date;
    char**   norm_field_names;

    qzdb_norm_map_t norm_map;   /* O(1) normalized-name → index */

    int version_code;

    uint32_t file_crc;
    int      crc_valid;

    /* Per-snapshot bounded GeoInfo decode cache (keyed by group<<40|entry_id).
     * Slot array of entry pointers; NULL == empty. Readers do a plain acquire
     * load, writers publish with a release CAS — no mutex on the query path,
     * which is what makes the "lock-free concurrent queries" claim true for C.
     * Declared as a plain pointer (not _Atomic) so this header stays valid C++
     * for the extern "C" consumers; the atomicity lives in qzdb_reader.c via
     * the __atomic_* builtins. */
    qzdb_cache_entry_t** geo_cache;
    uint32_t             geo_cache_cap;
    uint32_t             generation;     /* 实例代际计数：初始化为 1，每次 reload 自增，free 置 0 */
    /* 并发热更新与安全回收原语（不透明指针，保持头文件无 pthread 依赖） */
    void*                reload_lock;
    void*                reader_stripes; /* 64B 对齐分片读计数（消除多核缓存行乒乓） */
    int32_t              active_readers;
    int32_t              reloading;
} qzdb_reader_t;

typedef struct {
    char*    values[QZDB_MAX_FIELDS];
    uint64_t values_mask;  /* bit i = 1 if values[i] is heap-owned and must be freed */
    int      value_count;  /* valid entries in values[]; projection follows request order */
    int8_t   field_indices[QZDB_MAX_FIELDS]; /* schema index per output slot, -1 for unknown */
    uint8_t  projection_mode; /* 1 when values[] is a requested-field projection */
} qzdb_geo_info_t;

typedef struct {
    uint32_t geo_id;
    uint32_t asn_id;
    uint32_t usage_id;
} qzdb_ids_t;

/* Error codes */
typedef enum {
    QZDB_OK              =  0,
    QZDB_ERR_NOT_FOUND   = -1,
    QZDB_ERR_CORRUPTED   = -2,
    QZDB_ERR_OUT_OF_MEMORY = -3,
    QZDB_ERR_INVALID_PARAM = -4,
    QZDB_ERR_BAD_HEADER  = -5,
    QZDB_ERR_BAD_MAGIC   = -6,
    QZDB_ERR_UNSUPPORTED = -7,
    QZDB_ERR_BOUNDS      = -8,
} qzdb_error_t;

/* ---- Batch result (spec §8.2) ---- */
typedef struct {
    qzdb_geo_info_t info;
    int             error_code;
} qzdb_batch_result_t;

typedef void (*qzdb_find_callback)(int index, const qzdb_batch_result_t* result, void* user_data);

/* ---- ChainedReader (spec §9) ---- */
typedef struct qzdb_chain qzdb_chain_t;

/* ---- Registry (spec §3.2) ---- */
typedef struct qzdb_registry qzdb_registry_t;

const char* qzdb_strerror(int error_code);

/* ---- Lifecycle (canonical names; spec-compliant aliases below) ---- */
int  qzdb_init(qzdb_reader_t* ctx, const char* db_path);
int  qzdb_init_ex(qzdb_reader_t* ctx, const char* db_path, int verify_crc);
void qzdb_free(qzdb_reader_t* ctx);

/*
 * The C file-loader uses read-only mmap.  The cache capacity can be tuned at
 * compile time with -DQZDB_GEO_CACHE_CAP=N (power of two, default 16384).
 */
/* Buffer-based loading — default copy semantics (spec §4.1) */
int  qzdb_init_buffer(qzdb_reader_t* ctx, const uint8_t* buf, size_t len, int verify_crc);

/* Zero-copy variant — caller must keep buf alive & unchanged until qzdb_free */
int  qzdb_init_buffer_borrowed(qzdb_reader_t* ctx, const uint8_t* buf, size_t len, int verify_crc);

int  qzdb_reload(qzdb_reader_t* ctx, const char* db_path);
int  qzdb_reload_buffer(qzdb_reader_t* ctx, const uint8_t* buf, size_t len);

int  qzdb_set_group_index(qzdb_reader_t* ctx, int group_index);
int  qzdb_verify_crc(qzdb_reader_t* ctx);

/* Pre-fault the mmap'd data so the first queries don't take page faults.
 * Safe to call any time after a successful init. */
void qzdb_warmup(qzdb_reader_t* ctx);

/* IPv4 L2 表显式开关（必须在没有并发查询时调用；reload 会保留该设置）：
 *   mode 0 = auto：按 QZDB_V4_L2_MAX_BLOCKS（默认 3072 块 ≈ 3 MB）预算构建；
 *   mode 1 = force on：忽略默认预算，硬上界仍为 64 MB，OOM/超限回退逐位走查；
 *   mode 2 = off：释放并禁用 L2，纯 1-bit Trie（大库离散流量通常更快）。
 * 返回 QZDB_OK 或 QZDB_ERR_INVALID_PARAM。 */
int  qzdb_set_v4_l2(qzdb_reader_t* ctx, int mode);
/* 当前 L2 表占用字节数（l1 256 KB + l2 blocks*1 KB）；禁用/回退时为 0。 */
size_t qzdb_get_v4_l2_bytes(const qzdb_reader_t* ctx);

/* Nestable read-guard for callers holding borrowed pointers across multiple
 * queries (e.g. qzdb_find / qzdb_find_fields_fast / metadata getters) while
 * another thread may call qzdb_reload / qzdb_reload_buffer. */
void qzdb_read_begin(qzdb_reader_t* ctx);
void qzdb_read_end(qzdb_reader_t* ctx);

/* ---- Query ---- */
int      qzdb_find(qzdb_reader_t* ctx, const char* ip_str, qzdb_geo_info_t* result);
/* 带长度的 IP 查询入口：显式拒绝内嵌 NUL 字节，与其他 7 语言语义完全一致 */
int      qzdb_find_n(qzdb_reader_t* ctx, const char* ip_ptr, size_t ip_len, qzdb_geo_info_t* result);
int      qzdb_find_uint(qzdb_reader_t* ctx, uint32_t ip_int, qzdb_geo_info_t* result);
int      qzdb_find_v6(qzdb_reader_t* ctx, const uint8_t* ip_bin, qzdb_geo_info_t* result);
int      qzdb_find_bytes(qzdb_reader_t* ctx, const uint8_t ip_bin[16], qzdb_geo_info_t* result);
int      qzdb_find_str(qzdb_reader_t* ctx, const char* ip_str, char* out, size_t out_size);
int      qzdb_find_fields(qzdb_reader_t* ctx, const char* ip_str,
                          const char** fields, qzdb_geo_info_t* result);
int      qzdb_find_fields_uint(qzdb_reader_t* ctx, uint32_t ip_int,
                               const char** fields, qzdb_geo_info_t* result);

/* ---- Batch & streaming (spec §8) ---- */
int  qzdb_find_batch(qzdb_reader_t* ctx, const char** ips, int count,
                     qzdb_batch_result_t* results);
int  qzdb_find_each(qzdb_reader_t* ctx, const char** ips, int count,
                    qzdb_find_callback cb, void* user_data);

/* Caller-buffer (zero-heap-allocation) variants.
 * bufs 元素尺寸必须为 QZDB_VALUE_BUF_SIZE（§10.5 大整值定点展开需要 ~310 字节）。
 * 返回值采用计数约定：>0 = 写入 values 的字段数；0 = QZDB_OK 且未命中（零字段）；
 * <0 = 错误码（INVALID_PARAM / NOT_FOUND（reader 无对应地址族分区）/ CORRUPTED）。
 * 与 find/find_uint 的差异仅在未命中编码（计数 0 vs 错误码 -1），供零堆分配调用方区分。 */
int  qzdb_find_uint_buf(qzdb_reader_t* ctx, uint32_t ip_int,
                        char** values, char (*bufs)[QZDB_VALUE_BUF_SIZE], int buf_size);
int  qzdb_find_v6_buf(qzdb_reader_t* ctx, const uint8_t* ip_bin,
                      char** values, char (*bufs)[QZDB_VALUE_BUF_SIZE], int buf_size);
int  qzdb_find_fields_buf(qzdb_reader_t* ctx, const char* ip_str,
                          const char** field_names,
                          char** values, char (*bufs)[QZDB_VALUE_BUF_SIZE], int buf_size);
int  qzdb_find_fields_uint_buf(qzdb_reader_t* ctx, uint32_t ip_int,
                               const char** field_names,
                               char** values, char (*bufs)[QZDB_VALUE_BUF_SIZE], int buf_size);

/* Field value types in fast projection */
typedef enum {
    QZDB_TYPE_STRING = 0,   /* 字符串池借用指针 (val.str: const char*, len: size_t) */
    QZDB_TYPE_UINT   = 1,   /* 原生无符号整型 (如 ASN, val.u32: uint32_t) */
    QZDB_TYPE_FLOAT  = 2,   /* 原生浮点 (如 经纬度, val.f64: double) */
} qzdb_val_type_t;

typedef struct {
    qzdb_val_type_t type;
    uint8_t         has_value;  /* 1 = 命中并有效; 0 = 空值/未收录 */
    union {
        struct {
            const char* ptr;
            size_t      len;
        } str;
        uint32_t u32;
        double   f64;
    } val;
} qzdb_value_t;

/* ---- Zero-copy fast projection queries (v2.4+ / high-throughput) ----
 * 预解析字段索引 + 池内只读指针/原生数值零拷贝直取。
 *
 * 契约说明与生命周期约束 (LIFETIME CONTRACT):
 * 1. 字段索引预解析：在初始化阶段将字段名数组解析为整型索引 indices，遇到未知字段名时
 *    返回 QZDB_ERR_INVALID_PARAM 严格 fail-closed，杜绝未知字段静默穿透；
 * 2. 强类型安全直取：
 *    - 字符串类型字段（country, province, isp 等）：返回常驻池指针 val.str.ptr 与字节长度 val.str.len，零堆分配、零内存拷贝；
 *    - 原生整型字段（asn 等）：type 为 QZDB_TYPE_UINT，直接返回 val.u32 原生数值，无需经历整数转字符串再 atoi 的二次损耗；
 *    - 原生浮点字段（longitude, latitude 等）：type 为 QZDB_TYPE_FLOAT，直接返回 val.f64 原生数值；
 * 3. 并发安全与生命周期：快速接口只读借用内存池指针，因此【严禁在多线程并发执行查询的同时执行
 *    qzdb_reload / qzdb_reload_buffer 或 qzdb_free】；若需在线热更新且无法停止查询，请使用
 *    qzdb_registry_t 容器（隔离队列安全延迟回收），或在应用层通过原子指针持有不同 Reader 实例；
 * 4. 返回值：> 0 表示成功匹配字段数；0 表示 IP 未在库中命中；< 0 表示参数错误或索引越界。
 */
int  qzdb_resolve_field_indices(qzdb_reader_t* ctx, const char** field_names, int count, int* out_indices);
int  qzdb_find_fields_fast(qzdb_reader_t* ctx, const char* ip_str,
                           const int* indices, int count, const char** out_ptrs);
int  qzdb_find_fields_uint_fast(qzdb_reader_t* ctx, uint32_t ip_int,
                                const int* indices, int count, const char** out_ptrs);
int  qzdb_find_fields_v6_fast(qzdb_reader_t* ctx, const uint8_t* ip_bin,
                              const int* indices, int count, const char** out_ptrs);

int  qzdb_find_values_fast(qzdb_reader_t* ctx, const char* ip_str,
                           const int* indices, int count, qzdb_value_t* out_values);
int  qzdb_find_values_uint_fast(qzdb_reader_t* ctx, uint32_t ip_int,
                                const int* indices, int count, qzdb_value_t* out_values);
int  qzdb_find_values_v6_fast(qzdb_reader_t* ctx, const uint8_t* ip_bin,
                              const int* indices, int count, qzdb_value_t* out_values);
uint32_t qzdb_get_generation(const qzdb_reader_t* ctx);

/* ---- Low-level lookups ---- */
uint32_t qzdb_lookup_row_id(qzdb_reader_t* ctx, const char* ip_str);
uint32_t qzdb_lookup_row_id_uint(qzdb_reader_t* ctx, uint32_t ip_int);
uint32_t qzdb_lookup_row_id_v6(qzdb_reader_t* ctx, const uint8_t* ip_bin);
uint32_t qzdb_lookup_row_id_bytes(qzdb_reader_t* ctx, const uint8_t* ip_bytes, int len);
int      qzdb_lookup_ids(qzdb_reader_t* ctx, uint32_t row_id, qzdb_ids_t* out);
int      qzdb_parse_ip(const char* s, uint32_t* v4_out, uint8_t v6_out[16], int* is_v4);

/* ---- CIDR reverse lookup ---- */
char* qzdb_lookup_cidr(qzdb_reader_t* ctx, const char* ip_str, char* out, size_t out_size);
char* qzdb_lookup_cidr_uint(qzdb_reader_t* ctx, uint32_t ip_int, char* out, size_t out_size);
char* qzdb_lookup_cidr_bytes(qzdb_reader_t* ctx, const uint8_t* ip_bytes, int len,
                             char* out, size_t out_size);

/* ---- GeoInfo access ---- */
const char* qzdb_geo_info_get(qzdb_reader_t* ctx, const qzdb_geo_info_t* info, const char* name);
int         qzdb_geo_info_to_pipe(qzdb_reader_t* ctx, const qzdb_geo_info_t* info,
                                  char* out, size_t out_size);
const char* qzdb_geo_info_get_cidr(void);
void        qzdb_free_geo_info(qzdb_geo_info_t* info);

/* ---- Metadata introspection ---- */
const char*  qzdb_get_version(qzdb_reader_t* ctx);
const char*  qzdb_get_data_month(qzdb_reader_t* ctx);
const char*  qzdb_get_edition(qzdb_reader_t* ctx);
const char*  qzdb_get_scope(qzdb_reader_t* ctx);
const char*  qzdb_get_build_time(qzdb_reader_t* ctx);
const char*  qzdb_get_description(qzdb_reader_t* ctx);
int          qzdb_get_file_hash(qzdb_reader_t* ctx, char* out, size_t out_size);
const char** qzdb_get_field_names(qzdb_reader_t* ctx);
int          qzdb_get_field_count(qzdb_reader_t* ctx);
int          qzdb_has_field(qzdb_reader_t* ctx, const char* name);
int          qzdb_get_group_count(qzdb_reader_t* ctx);
int          qzdb_get_pool_count(qzdb_reader_t* ctx);
/* Header.VersionMask 原值（offset 6）。one-hot:
 * bit0=std bit1=asn bit2=pro bit3=max bit4=ult */
uint16_t     qzdb_get_version_mask(qzdb_reader_t* ctx);
/* qzdb_get_edition() 的判定依据：version_mask / metadata / inferred / unknown */
const char*  qzdb_get_edition_source(qzdb_reader_t* ctx);
/* qzdb_get_field_names() 的来源：metadata / edition / synthetic */
const char*  qzdb_get_field_names_source(qzdb_reader_t* ctx);
/* one-hot 掩码 → 档次名；非 one-hot 或越界返回 "" */
const char*  qzdb_edition_from_mask(uint16_t mask);

/* ---- UsageType helpers (spec §6.4) ---- */
/* Resolves usage_type by field name (correct). Requires ctx to map the
 * geo_info values[] array (which is schema-field-ordered) back to the
 * usage_type field. */
const char* qzdb_geo_usage_type(qzdb_reader_t* ctx, const qzdb_geo_info_t* info);
int         qzdb_usage_type_is_known(const char* raw);
const char* qzdb_usage_type_display_zh(const char* raw);
const char* qzdb_usage_type_display_en(const char* raw);
const char* qzdb_usage_type_description(const char* raw);

/* ---- ChainedReader (spec §9) ---- */
qzdb_chain_t* qzdb_chain_new(qzdb_reader_t** ctxs, int count, int mode);
int           qzdb_chain_find(qzdb_chain_t* chain, const char* ip, qzdb_geo_info_t* out);
int           qzdb_chain_find_uint(qzdb_chain_t* chain, uint32_t ip, qzdb_geo_info_t* out);
int           qzdb_chain_find_bytes(qzdb_chain_t* chain, const uint8_t ip16[16], qzdb_geo_info_t* out);
int           qzdb_chain_find_batch(qzdb_chain_t* chain, const char** ips, int count,
                                   qzdb_batch_result_t* results);
int           qzdb_chain_find_str(qzdb_chain_t* chain, const char* ip, char* buf, size_t size);
const char**  qzdb_chain_editions(qzdb_chain_t* chain, int* count);
const char**  qzdb_chain_scopes(qzdb_chain_t* chain, int* count);
const char**  qzdb_chain_data_months(qzdb_chain_t* chain, int* count);
void          qzdb_chain_free(qzdb_chain_t* chain);

/* Chain mode constants */
#define QZDB_CHAIN_FALLBACK        0
#define QZDB_CHAIN_MERGE           1
#define QZDB_CHAIN_MERGE_OVERRIDE  2

/* ---- Registry (spec §3.2) ----
 * 线程安全的命名 Reader 容器（双轨生命周期）：
 *   1. 推荐高频热更路径：qzdb_registry_acquire() 获取带引用计数租约的 Reader，
 *      用毕调用 qzdb_registry_release() 归还；同名重注册/注销后，旧快照在最后一个
 *      租约归还时立即原子回收（munmap + free），无内存增长、无并发 UAF。
 *      性能建议：高并发场景请按 worker 线程或批次 acquire 一次复用，避免每次单条查询都
 *      加锁/原子递增 refcount；且 qzdb_registry_release() 仅可传入 acquire() 返回的指针。
 *   2. 遗留兼容路径（不建议在高频热更场景使用）：qzdb_registry_get() 返回无租约借用指针；
 *      被借用过的旧快照会保守延后至 qzdb_registry_free() 统一回收，保证存量调用兼容且不 UAF。 */
qzdb_registry_t* qzdb_registry_new(void);
void             qzdb_registry_free(qzdb_registry_t* reg);
int              qzdb_registry_register(qzdb_registry_t* reg, const char* name, const char* path);
int              qzdb_registry_register_buffer(qzdb_registry_t* reg, const char* name,
                                              const uint8_t* buffer, size_t size);
qzdb_reader_t*   qzdb_registry_get(qzdb_registry_t* reg, const char* name);
qzdb_reader_t*   qzdb_registry_acquire(qzdb_registry_t* reg, const char* name);
void             qzdb_registry_release(qzdb_reader_t* reader);
void             qzdb_registry_unregister(qzdb_registry_t* reg, const char* name);
int              qzdb_registry_count(qzdb_registry_t* reg);

/* ---- Spec-compliant aliases (Appendix A.8 naming) ---- */
#define qzdb_open(path, ctxptr)         qzdb_init_ex(ctxptr, path, 1)
#define qzdb_open_buffer(buf, sz, ctxptr) qzdb_init_buffer(ctxptr, buf, sz, 1)
#define qzdb_open_buffer_borrowed(buf, sz, ctxptr) qzdb_init_buffer_borrowed(ctxptr, buf, sz, 1)
#define qzdb_open_ex(path, crc, group, ctxptr) qzdb_open_ex_impl(path, crc, group, ctxptr)
#define qzdb_close(ctx)                 qzdb_free(ctx)
static inline int qzdb_open_ex_impl(const char* path, int verify_crc, int group_index, qzdb_reader_t* ctx) {
    int rc = qzdb_init_ex(ctx, path, verify_crc);
    if (rc == QZDB_OK && group_index > 0) rc = qzdb_set_group_index(ctx, group_index);
    return rc;
}

#ifdef __cplusplus
}
#endif

#endif
