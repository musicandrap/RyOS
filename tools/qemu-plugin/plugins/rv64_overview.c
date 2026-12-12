/* 广+深【结构】探针 —— 锁定"设计臃肿"的怀疑对象,不找小税。
 *
 * 广(每类陷入的频次与代价):
 *   - trap 分类学: 在 __trap_from_user 首指令读 scause → ecall / 取指缺页 / load缺页 / store缺页 / 时钟 / 外部
 *   - syscall 直方图: scause==8 时读 a7 → 每个 syscall 号调用了多少次(fork/exec/read/write/mmap/futex 一目了然)
 *   - 关键导出量: 【每次陷入平均花多少条内核指令】 —— 直接对标 Linux 的 ~200-300
 *   - 每 vCPU: 总指令/内核指令/satp写(整表刷)/sfence/WFI
 * 深(内核指令花在哪个函数):
 *   - 每个内核 TB 一个计数器(无锁原子累加),退出时按 PC 聚合 → top-N
 *   - 配合 nm 映射到符号 = 内核指令的函数级画像
 *
 * 用法: -plugin ./libstruct2.so,tu=0x<__trap_from_user>,tk=0x<__trap_from_kernel>,cpy=0x<memcpy>,set=0x<memset>,mov=0x<memmove>
 */
#include <inttypes.h>
#include <stdint.h>
#include <string.h>
#include <stdio.h>
#include <glib.h>
#include <qemu-plugin.h>
QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

#define MAXV 16
#define KBASE 0xffffffc000000000ULL
#define WFI_OP 0x10500073u
#define NSYS 512

/* ---- 广 ---- */
static uint64_t insns[MAXV], kinsns[MAXV], satpw[MAXV], sfence[MAXV], wfis[MAXV];
static uint64_t trap_u[MAXV], trap_k[MAXV];
static uint64_t sc_ecall, sc_ifault, sc_lfault, sc_sfault, sc_timer, sc_ext, sc_soft, sc_other;
static uint64_t syscnt[NSYS], sysunk;
/* ---- 深 ---- */
struct tbi { uint64_t pc; uint64_t cnt; uint32_t n; uint8_t k; };
static GPtrArray *tbs;
static GMutex mtx;
/* ---- memcpy/memset/memmove 调用者(延续上一轮) ---- */
static GHashTable *hcpy, *hset, *hmov;
static struct qemu_plugin_register *a0_h, *a1_h, *a2_h, *a7_h, *sc_h, *ra_h;
static uint64_t TU = 0, TK = 0, CPY = 0, SET = 0, MOV = 0;
static uint64_t cbo_zero_exec;
static uint64_t phase_begin_count, phase_end_count, phase_read_failures;
static uint64_t phase_lookalikes;
static int phase_active;
static GByteArray *phase_read_scratch[MAXV];
static GByteArray *register_scratch[MAXV];

static void vinit(qemu_plugin_id_t id, unsigned int v)
{
    if (v < MAXV) {
        if (!phase_read_scratch[v])
            phase_read_scratch[v] = g_byte_array_sized_new(256);
        if (!register_scratch[v])
            register_scratch[v] = g_byte_array_sized_new(8);
    }
    if (a7_h && sc_h) return;
    GArray *r = qemu_plugin_get_registers();
    if (!r) return;
    for (guint i = 0; i < r->len; i++) {
        qemu_plugin_reg_descriptor *d = &g_array_index(r, qemu_plugin_reg_descriptor, i);
        if (!d->name) continue;
        if (!strcmp(d->name, "a0")) a0_h = d->handle;
        else if (!strcmp(d->name, "a1")) a1_h = d->handle;
        else if (!strcmp(d->name, "a2")) a2_h = d->handle;
        else if (!strcmp(d->name, "a7")) a7_h = d->handle;
        else if (!strcmp(d->name, "scause")) sc_h = d->handle;
        else if (!strcmp(d->name, "ra")) ra_h = d->handle;
    }
    g_array_free(r, TRUE);
}

static uint64_t rd(unsigned int v, struct qemu_plugin_register *h)
{
    if (v >= MAXV || !h || !register_scratch[v]) return 0;
    GByteArray *b = register_scratch[v];
    g_byte_array_set_size(b, 0);
    qemu_plugin_read_register(h, b);
    uint64_t value = 0;
    if (b->len >= 8) memcpy(&value, b->data, 8);
    else if (b->len) memcpy(&value, b->data, b->len);
    return value;
}

static void bump(GHashTable *h, uint64_t k, uint64_t by)
{
    g_mutex_lock(&mtx);
    uint64_t c = (uint64_t)(uintptr_t)g_hash_table_lookup(h, (gpointer)k);
    g_hash_table_insert(h, (gpointer)k, (gpointer)(uintptr_t)(c + by));
    g_mutex_unlock(&mtx);
}

/* 每个 TB 执行:累总指令 + 内核指令,内核 TB 无锁累到自己的计数器 */
static void tb_exec(unsigned int v, void *ud)
{
    struct tbi *t = ud;
    if (!__atomic_load_n(&phase_active, __ATOMIC_ACQUIRE)) return;
    if (v < MAXV) {
        insns[v] += t->n;
        if (t->k) kinsns[v] += t->n;
    }
    if (t->k) __atomic_fetch_add(&t->cnt, t->n, __ATOMIC_RELAXED);
}

static int starts_with(const uint8_t *buffer, size_t length, const char *prefix)
{
    size_t prefix_length = strlen(prefix);
    return length >= prefix_length && !memcmp(buffer, prefix, prefix_length);
}

static int contains_bytes(const uint8_t *buffer, size_t length,
                          const char *needle)
{
    size_t needle_length = strlen(needle);
    if (needle_length == 0 || length < needle_length) return 0;
    for (size_t offset = 0; offset <= length - needle_length; ++offset) {
        if (!memcmp(buffer + offset, needle, needle_length)) return 1;
    }
    return 0;
}

static void observe_phase_boundary(unsigned int v)
{
    static const char begin[] = "[RYOS-OBS BEGIN] ";
    static const char end[] = "[RYOS-OBS END] ";
    uint64_t fd = rd(v, a0_h), address = rd(v, a1_h), length = rd(v, a2_h);
    GByteArray *scratch;

    if (v >= MAXV || fd != 1 || length == 0 || length > 256) return;
    scratch = phase_read_scratch[v];
    if (!scratch) return;
    g_byte_array_set_size(scratch, 0);
    if (!qemu_plugin_read_memory_vaddr(address, scratch, length) ||
        scratch->len != length) {
        __atomic_fetch_add(&phase_read_failures, 1, __ATOMIC_RELAXED);
        return;
    }
    if (starts_with(scratch->data, scratch->len, begin)) {
        __atomic_fetch_add(&phase_begin_count, 1, __ATOMIC_RELAXED);
        __atomic_store_n(&phase_active, 1, __ATOMIC_RELEASE);
    } else if (starts_with(scratch->data, scratch->len, end)) {
        __atomic_fetch_add(&phase_end_count, 1, __ATOMIC_RELAXED);
        __atomic_store_n(&phase_active, 0, __ATOMIC_RELEASE);
    } else if (contains_bytes(scratch->data, scratch->len, "RYOS-OBS")) {
        __atomic_fetch_add(&phase_lookalikes, 1, __ATOMIC_RELAXED);
    }
}

/* 用户态陷入内核的唯一入口:一次读全 trap 画像 */
static void tu_exec(unsigned int v, void *u)
{
    uint64_t c = rd(v, sc_h);
    if (!(c >> 63) && c == 8 && rd(v, a7_h) == 64)
        observe_phase_boundary(v);
    if (!__atomic_load_n(&phase_active, __ATOMIC_ACQUIRE)) return;
    if (v < MAXV) trap_u[v]++;
    if (c >> 63) {                       /* 中断 */
        uint64_t code = c & 0xfff;
        if (code == 5) __atomic_fetch_add(&sc_timer, 1, __ATOMIC_RELAXED);
        else if (code == 9) __atomic_fetch_add(&sc_ext, 1, __ATOMIC_RELAXED);
        else if (code == 1) __atomic_fetch_add(&sc_soft, 1, __ATOMIC_RELAXED);
        else __atomic_fetch_add(&sc_other, 1, __ATOMIC_RELAXED);
        return;
    }
    switch (c) {                          /* 异常 */
    case 8:                               /* U 态 ecall = syscall */
        __atomic_fetch_add(&sc_ecall, 1, __ATOMIC_RELAXED);
        { uint64_t n = rd(v, a7_h);
          if (n < NSYS) __atomic_fetch_add(&syscnt[n], 1, __ATOMIC_RELAXED);
          else __atomic_fetch_add(&sysunk, 1, __ATOMIC_RELAXED); }
        break;
    case 12: __atomic_fetch_add(&sc_ifault, 1, __ATOMIC_RELAXED); break;
    case 13: __atomic_fetch_add(&sc_lfault, 1, __ATOMIC_RELAXED); break;
    case 15: __atomic_fetch_add(&sc_sfault, 1, __ATOMIC_RELAXED); break;
    default: __atomic_fetch_add(&sc_other, 1, __ATOMIC_RELAXED); break;
    }
}
static void tk_exec(unsigned int v, void *u) { if (v < MAXV && __atomic_load_n(&phase_active, __ATOMIC_RELAXED)) trap_k[v]++; }
static void satp_exec(unsigned int v, void *u) { if (v < MAXV && __atomic_load_n(&phase_active, __ATOMIC_RELAXED)) satpw[v]++; }
static void sfence_exec(unsigned int v, void *u) { if (v < MAXV && __atomic_load_n(&phase_active, __ATOMIC_RELAXED)) sfence[v]++; }
static void wfi_exec(unsigned int v, void *u) { if (v < MAXV && __atomic_load_n(&phase_active, __ATOMIC_RELAXED)) wfis[v]++; }
static void cpy_exec(unsigned int v, void *u) { if (__atomic_load_n(&phase_active, __ATOMIC_RELAXED)) bump(hcpy, rd(v, ra_h), rd(v, a2_h)); }
static void set_exec(unsigned int v, void *u) { if (__atomic_load_n(&phase_active, __ATOMIC_RELAXED)) bump(hset, rd(v, ra_h), rd(v, a2_h)); }
static void mov_exec(unsigned int v, void *u) { if (__atomic_load_n(&phase_active, __ATOMIC_RELAXED)) bump(hmov, rd(v, ra_h), rd(v, a2_h)); }
static void cbo_zero_exec_cb(unsigned int v, void *u)
{
    if (!__atomic_load_n(&phase_active, __ATOMIC_RELAXED)) return;
    __atomic_fetch_add(&cbo_zero_exec, 1, __ATOMIC_RELAXED);
}

static void tb_trans(qemu_plugin_id_t id, struct qemu_plugin_tb *tb)
{
    uint64_t va = qemu_plugin_tb_vaddr(tb);
    size_t n = qemu_plugin_tb_n_insns(tb);
    struct tbi *t = g_new0(struct tbi, 1);
    t->pc = va; t->n = (uint32_t)n; t->k = (va >= KBASE);
    if (t->k) { g_mutex_lock(&mtx); g_ptr_array_add(tbs, t); g_mutex_unlock(&mtx); }
    qemu_plugin_register_vcpu_tb_exec_cb(tb, tb_exec, QEMU_PLUGIN_CB_NO_REGS, t);

    for (size_t i = 0; i < n; i++) {
        struct qemu_plugin_insn *ins = qemu_plugin_tb_get_insn(tb, i);
        uint64_t iva = qemu_plugin_insn_vaddr(ins);
        if (TU && iva == TU) qemu_plugin_register_vcpu_insn_exec_cb(ins, tu_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (TK && iva == TK) qemu_plugin_register_vcpu_insn_exec_cb(ins, tk_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        if (CPY && iva == CPY) qemu_plugin_register_vcpu_insn_exec_cb(ins, cpy_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (SET && iva == SET) qemu_plugin_register_vcpu_insn_exec_cb(ins, set_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (MOV && iva == MOV) qemu_plugin_register_vcpu_insn_exec_cb(ins, mov_exec, QEMU_PLUGIN_CB_R_REGS, NULL);

        uint32_t op = 0;
        if (qemu_plugin_insn_data(ins, &op, sizeof(op)) < 4) continue;
        unsigned opc = op & 0x7f, f3 = (op >> 12) & 7, f7 = (op >> 25) & 0x7f,
                 rs1 = (op >> 15) & 0x1f, csr = (op >> 20) & 0xfff;
        int is_csr_w = (opc == 0x73) && ((f3 == 1) || ((f3 == 2 || f3 == 3) && rs1 != 0) || (f3 >= 5 && f3 <= 7));
        if (opc == 0x73 && f3 == 0 && f7 == 0x09)
            qemu_plugin_register_vcpu_insn_exec_cb(ins, sfence_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        else if (is_csr_w && csr == 0x180)
            qemu_plugin_register_vcpu_insn_exec_cb(ins, satp_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        if (op == WFI_OP)
            qemu_plugin_register_vcpu_insn_exec_cb(ins, wfi_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        /* CBO.ZERO: funct12=4, funct3=2, rd=x0, opcode=MISC-MEM；忽略 rs1。 */
        if ((op & 0xfff07fffU) == 0x0040200fU)
            qemu_plugin_register_vcpu_insn_exec_cb(
                ins, cbo_zero_exec_cb, QEMU_PLUGIN_CB_NO_REGS, NULL);
    }
}

static gint cmp_desc(gconstpointer a, gconstpointer b)
{
    uint64_t x = ((const struct tbi *)a)->cnt, y = ((const struct tbi *)b)->cnt;
    return (y > x) - (y < x);
}

struct callsite { uint64_t ra; uint64_t bytes; };

static gint cmp_callsite(gconstpointer a, gconstpointer b)
{
    uint64_t x = ((const struct callsite *)a)->bytes;
    uint64_t y = ((const struct callsite *)b)->bytes;
    return (y > x) - (y < x);
}

static void dump_cs(GString *o, const char *tag, GHashTable *h)
{
    GHashTableIter it; gpointer k, val; uint64_t tot = 0;
    GArray *rows = g_array_new(FALSE, FALSE, sizeof(struct callsite));
    g_hash_table_iter_init(&it, h);
    while (g_hash_table_iter_next(&it, &k, &val)) {
        struct callsite row = {
            .ra = (uint64_t)(uintptr_t)k,
            .bytes = (uint64_t)(uintptr_t)val,
        };
        tot += row.bytes;
        g_array_append_val(rows, row);
    }
    g_array_sort(rows, cmp_callsite);
    g_string_append_printf(o, "[%s] total_bytes=%" PRIu64 " callers=%u\n",
                           tag, tot, rows->len);
    for (guint i = 0; i < rows->len && i < 30; ++i) {
        struct callsite *row = &g_array_index(rows, struct callsite, i);
        g_string_append_printf(o,
            "CALLSITE primitive=%s rank=%u ra=%#" PRIx64
            " bytes=%" PRIu64 " share=%.3f%%\n",
            tag, i + 1, row->ra, row->bytes,
            tot ? 100.0 * row->bytes / tot : 0.0);
    }
    g_array_free(rows, TRUE);
}

static void atexit_cb(qemu_plugin_id_t id, void *p)
{
    g_autoptr(GString) o = g_string_new("\n========== [STRUCT] 广: per-vCPU ==========\n");
    g_string_append_printf(o,
        "OBS_WINDOW begin=%" PRIu64 " end=%" PRIu64
        " read_failures=%" PRIu64 " lookalikes=%" PRIu64
        " active=%d\n",
        phase_begin_count, phase_end_count, phase_read_failures,
        phase_lookalikes,
        __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE));
    uint64_t ti = 0, tk = 0, ts = 0, tf = 0, tw = 0, tu = 0, tkk = 0;
    for (int v = 0; v < MAXV; v++) {
        if (!insns[v] && !wfis[v]) continue;
        g_string_append_printf(o,
            "vcpu%2d: insn=%14" PRIu64 " kern=%12" PRIu64 "(%.0f%%) trapU=%9" PRIu64 " trapK=%9" PRIu64
            " satpW=%9" PRIu64 " sfence=%8" PRIu64 " wfi=%8" PRIu64 "\n",
            v, insns[v], kinsns[v], insns[v] ? 100.0 * kinsns[v] / insns[v] : 0,
            trap_u[v], trap_k[v], satpw[v], sfence[v], wfis[v]);
        ti += insns[v]; tk += kinsns[v]; ts += satpw[v]; tf += sfence[v];
        tw += wfis[v]; tu += trap_u[v]; tkk += trap_k[v];
    }
    g_string_append_printf(o,
        "TOTAL : insn=%14" PRIu64 " kern=%12" PRIu64 "(%.1f%%) trapU=%9" PRIu64 " trapK=%9" PRIu64
        " satpW=%9" PRIu64 " sfence=%8" PRIu64 " wfi=%8" PRIu64 "\n",
        ti, tk, ti ? 100.0 * tk / ti : 0, tu, tkk, ts, tf, tw);

    g_string_append_printf(o, "\n========== [STRUCT] 广: trap 分类学 ==========\n");
    uint64_t faults = sc_ifault + sc_lfault + sc_sfault;
    uint64_t alltrap = sc_ecall + faults + sc_timer + sc_ext + sc_soft + sc_other;
    g_string_append_printf(o,
        "syscall(ecall)=%" PRIu64 "  缺页合计=%" PRIu64 " (取指=%" PRIu64 " load=%" PRIu64 " store=%" PRIu64 ")\n"
        "时钟中断=%" PRIu64 "  外部中断=%" PRIu64 "  软中断=%" PRIu64 "  其他=%" PRIu64 "  合计=%" PRIu64 "\n",
        sc_ecall, faults, sc_ifault, sc_lfault, sc_sfault,
        sc_timer, sc_ext, sc_soft, sc_other, alltrap);
    if (alltrap) {
        g_string_append_printf(o, "占比: syscall=%.1f%% 缺页=%.1f%% 时钟=%.1f%% 外部=%.1f%%\n",
            100.0 * sc_ecall / alltrap, 100.0 * faults / alltrap,
            100.0 * sc_timer / alltrap, 100.0 * sc_ext / alltrap);
    }
    g_string_append_printf(o, "\n>>> 核心导出量 <<<\n");
    if (alltrap) g_string_append_printf(o, "  每次陷入平均内核指令 = %.0f  (Linux 简单 syscall 约 200-300)\n",
                                        (double)tk / alltrap);
    if (sc_ecall) g_string_append_printf(o, "  每次 syscall 平均内核指令(粗略上界) = %.0f\n", (double)tk / sc_ecall);
    if (ts) g_string_append_printf(o, "  每次陷入摊到 satp 写 = %.3f   每次陷入摊到 sfence = %.3f\n",
                                   (double)ts / (alltrap ? alltrap : 1), (double)tf / (alltrap ? alltrap : 1));

    g_string_append_printf(o, "\n========== [STRUCT] 广: syscall 直方图 (top 30) ==========\n");
    {
        int idx[NSYS]; int m = 0;
        for (int i = 0; i < NSYS; i++) if (syscnt[i]) idx[m++] = i;
        for (int i = 0; i < m; i++)
            for (int j = i + 1; j < m; j++)
                if (syscnt[idx[j]] > syscnt[idx[i]]) { int t2 = idx[i]; idx[i] = idx[j]; idx[j] = t2; }
        for (int i = 0; i < m && i < 30; i++)
            g_string_append_printf(o, "  nr=%3d  %12" PRIu64 "  (%.1f%%)\n",
                idx[i], syscnt[idx[i]], sc_ecall ? 100.0 * syscnt[idx[i]] / sc_ecall : 0);
        if (sysunk) g_string_append_printf(o, "  nr>=512: %" PRIu64 "\n", sysunk);
    }

    g_string_append_printf(o, "\n========== [STRUCT] 深: 内核指令 PC 直方图 (top 60) ==========\n");
    {
        GHashTable *agg = g_hash_table_new(NULL, NULL);
        for (guint i = 0; i < tbs->len; i++) {
            struct tbi *t = g_ptr_array_index(tbs, i);
            if (!t->cnt) continue;
            uint64_t c = (uint64_t)(uintptr_t)g_hash_table_lookup(agg, (gpointer)t->pc);
            g_hash_table_insert(agg, (gpointer)t->pc, (gpointer)(uintptr_t)(c + t->cnt));
        }
        GArray *arr = g_array_new(FALSE, FALSE, sizeof(struct tbi));
        GHashTableIter it; gpointer k, val;
        g_hash_table_iter_init(&it, agg);
        while (g_hash_table_iter_next(&it, &k, &val)) {
            struct tbi e = { .pc = (uint64_t)k, .cnt = (uint64_t)(uintptr_t)val, .n = 0, .k = 1 };
            g_array_append_val(arr, e);
        }
        g_array_sort(arr, cmp_desc);
        g_string_append_printf(o, "(内核指令合计 %" PRIu64 ", 不同内核 TB 起始 PC %u 个)\n", tk, arr->len);
        for (guint i = 0; i < arr->len && i < 60; i++) {
            struct tbi *e = &g_array_index(arr, struct tbi, i);
            g_string_append_printf(o, "  %2u. pc=%#018" PRIx64 "  insn=%14" PRIu64 "  %.2f%%\n",
                i + 1, e->pc, e->cnt, tk ? 100.0 * e->cnt / tk : 0);
        }
    }
    g_string_append_printf(o, "\n========== [STRUCT] 内存原语调用者 ==========\n");
    dump_cs(o, "MEMCPY", hcpy);
    dump_cs(o, "MEMSET", hset);
    dump_cs(o, "MEMMOVE", hmov);
    g_string_append_printf(o, "[CBO.ZERO] exec=%" PRIu64 "\n", cbo_zero_exec);
    qemu_plugin_outs(o->str);
    for (int v = 0; v < MAXV; ++v) {
        if (phase_read_scratch[v]) {
            g_byte_array_free(phase_read_scratch[v], TRUE);
            phase_read_scratch[v] = NULL;
        }
        if (register_scratch[v]) {
            g_byte_array_free(register_scratch[v], TRUE);
            register_scratch[v] = NULL;
        }
    }
}

QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id, const qemu_info_t *info,
                                           int argc, char **argv)
{
    tbs = g_ptr_array_new();
    hcpy = g_hash_table_new(NULL, NULL);
    hset = g_hash_table_new(NULL, NULL);
    hmov = g_hash_table_new(NULL, NULL);
    for (int i = 0; i < argc; i++) {
        char *a = argv[i];
        if (!strncmp(a, "tu=", 3)) TU = g_ascii_strtoull(a + 3, NULL, 0);
        else if (!strncmp(a, "tk=", 3)) TK = g_ascii_strtoull(a + 3, NULL, 0);
        else if (!strncmp(a, "cpy=", 4)) CPY = g_ascii_strtoull(a + 4, NULL, 0);
        else if (!strncmp(a, "set=", 4)) SET = g_ascii_strtoull(a + 4, NULL, 0);
        else if (!strncmp(a, "mov=", 4)) MOV = g_ascii_strtoull(a + 4, NULL, 0);
    }
    qemu_plugin_register_vcpu_init_cb(id, vinit);
    qemu_plugin_register_vcpu_tb_trans_cb(id, tb_trans);
    qemu_plugin_register_atexit_cb(id, atexit_cb, NULL);
    return 0;
}
