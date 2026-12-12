/*
 * LoongArch64 Phase1 instruction baseline for RyOS.
 *
 * The existing struct2/struct4 probes are RISC-V specific: they read scause
 * and decode satp/sfence.vma.  This probe instead uses the contest QEMU's
 * LoongArch register names and the measured ELF.  Because this QEMU does not
 * expose ESTAT as a plugin register, the runner disassembles get_trap_type,
 * locates its unique `csrrd $rN, 5`, and passes both the following instruction
 * address and N.  The callback therefore samples the actual compiler-selected
 * GPR after the CSR read, without assuming a fixed ABI register.  It records:
 *
 *   1. user/kernel trap counts and ESTAT exception/interrupt classes;
 *   2. total and kernel dynamic instruction counts per vCPU;
 *   3. target-independent mnemonic classes and LA privileged operations;
 *   4. top kernel basic blocks by dynamic instruction count;
 *   5. memcpy/memset/memmove byte volume and hottest caller;
 *   6. approximate trap-to-restore instruction cost.
 *
 * Required arguments:
 *   tc=0x... tce=0x...
 *                 __trap_common / __trap_common_end
 *   tu=0x... tuc=0x...
 *                 __trap_from_user / __trap_from_user_context_ready
 *   tk=0x... tke=0x... tks=0x... tkr=0x...
 *                 kernel entry / end / CSR-ready / frame-ready hooks
 *   tr=0x...     __restore
 *   estat=0x...  ELF-resolved instruction after get_trap_type reads ESTAT
 *   estatreg=N    ELF-disassembled destination GPR of that ESTAT read
 *   urw=0x... urwe=0x... urwr=0x...
 *                 user-rw entry / ESTAT-ready / return
 *   tlbfill=0x... tlbfillend=0x...
 *   tlbbreak=0x... tlbbreakend=0x... pamask=0x...
 *   kbase=0x...  `skernel` resolved from the measured ELF
 * Optional:
 *   cpy=0x... set=0x... mov=0x...
 *   classes=1     enable exact broad instruction classes (higher overhead)
 *   retired=1     enable exact per-instruction retired counters for short runs
 *   autowrite=1   derive the phase window from the buildstorm boundary lines
 */
#include <inttypes.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <stdio.h>
#include <glib.h>
#include <qemu-plugin.h>

QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

#define MAXV 16
#define NSYS 512
#define MAX_TRAP_COMMON_STEPS 32
#define MAX_KERNEL_TRAP_STEPS 128
#define PROLOGUE_SAMPLES 5
#define NR_WRITE 64
#define NR_GETPID 172
#define MARKER_MAGIC UINT64_C(0x52594f5350484131)
#define MARKER_BEGIN UINT64_C(0x424547494e000001)
#define MARKER_END UINT64_C(0x454e440000000002)
#define RMETA_MAP_BEGIN UINT64_C(0x1001)
#define RMETA_TOUCH_BEGIN UINT64_C(0x1002)
#define RMETA_TOUCH_END UINT64_C(0x1003)
#define RMETA_UNMAP_DONE UINT64_C(0x1004)
#define RMETA_WORKER_DONE UINT64_C(0x1005)
#define RMETA_RUSTC_BEGIN UINT64_C(0x2001)
#define RMETA_RUSTC_END UINT64_C(0x2002)
#define RMETA_PAGE_SIZE UINT64_C(4096)

enum insn_class {
    IC_OTHER,
    IC_LOAD,
    IC_STORE,
    IC_BRANCH,
    IC_ATOMIC,
    IC_CSR,
    IC_TLB,
    IC_BARRIER,
    IC_IDLE,
    IC_SYSCALL,
    IC_FLOAT,
    IC_VECTOR,
    IC_COUNT
};

static const char *const insn_class_name[IC_COUNT] = {
    "other/alu", "load", "store", "branch/call", "atomic",
    "csr/iocsr/ertn", "tlb", "barrier", "idle", "syscall",
    "float", "lsx/lasx"
};

enum special_op {
    SP_CSR_READ,
    SP_CSR_WRITE,
    SP_CSR_ASID_WRITE,
    SP_CSR_PGDL_WRITE,
    SP_CSR_PGDH_WRITE,
    SP_CSR_EENTRY_WRITE,
    SP_CSR_TIMER_WRITE,
    SP_IOCSR_WRITE,
    SP_INVTLB,
    SP_INVTLB_OP0,
    SP_INVTLB_OP4,
    SP_INVTLB_OP5,
    SP_INVTLB_OTHER,
    SP_TLBFILL,
    SP_LDDIR,
    SP_LDPTE,
    SP_IDLE,
    SP_ERTN,
    SP_DBAR,
    SP_IBAR,
    SP_FA_ENTRY,
    SP_FA_INVTLB_OP0,
    SP_FA_INVTLB_OP4,
    SP_FA_INVTLB_OP5,
    SP_FA_INVTLB_OTHER,
    SP_FA_DBAR0,
    SP_FA_DBAR18,
    SP_FA_DBAR20,
    SP_FA_DBAR_OTHER,
    SP_COUNT
};

static const char *const special_name[SP_COUNT] = {
    "csrrd", "csr-write", "asid-write", "pgdl-write", "pgdh-write",
    "eentry-write", "timer-csr-write", "iocsr-write", "invtlb",
    "invtlb-op0", "invtlb-op4", "invtlb-op5", "invtlb-other",
    "tlbfill", "lddir", "ldpte", "idle", "ertn", "dbar", "ibar",
    "fa-entry", "fa-invtlb-op0", "fa-invtlb-op4", "fa-invtlb-op5",
    "fa-invtlb-other", "fa-dbar0", "fa-dbar18", "fa-dbar20",
    "fa-dbar-other"
};

enum trap_class {
    TC_SYSCALL,
    TC_PF_LOAD,
    TC_PF_STORE,
    TC_PF_FETCH,
    TC_TIMER,
    TC_EXTERNAL,
    TC_IPI,
    TC_SOFT,
    TC_PMI,
    TC_BREAK,
    TC_ILLEGAL,
    TC_PRIVILEGE,
    TC_ADDRESS,
    TC_ALIGN,
    TC_BOUNDS,
    TC_FPD,
    TC_SXD,
    TC_ASXD,
    TC_OTHER,
    TC_COUNT
};

static const char *const trap_name[TC_COUNT] = {
    "syscall", "page-load", "page-store/modify", "page-fetch",
    "timer-irq", "external-irq", "ipi", "software-irq", "pmu-irq",
    "breakpoint", "illegal-insn", "privilege", "address-error",
    "unaligned", "bounds", "fp-disabled", "lsx-disabled",
    "lasx-disabled", "other"
};

struct tb_info {
    uint64_t pc;
    uint64_t exec_insns; /* populated only in the exit-time merged hot list */
    uint32_t n;
    uint16_t classes[IC_COUNT];
    uint16_t special[SP_COUNT];
    uint8_t kernel;
    struct qemu_plugin_scoreboard *executed;
    uint64_t phase_begin_insns;
    uint64_t phase_end_insns;
};

/*
 * Keep the exact high-volume counters in QEMU scoreboards.  Inline additions
 * are emitted into translated code, avoiding one C callback plus 27 fixed
 * counter updates for every guest translation block.
 */
struct vcpu_counters {
    uint64_t user_insns;
    uint64_t kernel_insns;
    uint64_t retired_user_insns;
    uint64_t retired_kernel_insns;
    uint64_t syscall_opcode_sequence;
    uint64_t total_classes[IC_COUNT];
    uint64_t kernel_classes[IC_COUNT];
    uint64_t total_special[SP_COUNT];
    uint64_t kernel_special[SP_COUNT];
    uint64_t trap_common_steps[MAX_TRAP_COMMON_STEPS];
    uint64_t kernel_trap_steps[MAX_KERNEL_TRAP_STEPS];
};

static struct qemu_plugin_scoreboard *counters;
static uint32_t vcpu_seen;
static gboolean count_instruction_classes;
static gboolean count_exact_retired;
static gboolean collect_details = TRUE;
static gboolean phase_from_write;
static uint64_t RMETA_TOUCH_PC, RMETA_TOUCH_PC_END;
static uint64_t trap_user[MAXV], kernel_handler_entry[MAXV];
static uint64_t phase_trap_user[MAXV], phase_kernel_handler_entry[MAXV];

static uint64_t trap_count[TC_COUNT], trap_cost[TC_COUNT], trap_cost_pairs[TC_COUNT];
static uint64_t kernel_trap_count[TC_COUNT];
static uint64_t phase_trap_count[TC_COUNT], phase_trap_cost[TC_COUNT];
static uint64_t phase_trap_cost_pairs[TC_COUNT];
static uint64_t phase_kernel_trap_count[TC_COUNT];
static uint64_t syscall_count[NSYS], syscall_cost[NSYS], syscall_cost_pairs[NSYS];
static uint64_t phase_syscall_count[NSYS], phase_syscall_cost[NSYS];
static uint64_t phase_syscall_cost_pairs[NSYS];
static uint64_t unknown_syscalls;
static uint64_t estat_samples, kernel_estat_samples, estat_without_user_entry;
static uint64_t marker_syscalls, marker_estat, marker_restore;
static uint64_t restore_without_pair, context_overwrites;
static uint64_t sync_cost_pairs, async_or_migrated_pairs;

static uint64_t raw_ecode[64], kernel_raw_ecode[64];
static uint64_t phase_raw_ecode[64], phase_kernel_raw_ecode[64];
static uint64_t raw_is_bits[13], kernel_raw_is_bits[13];
static uint64_t phase_raw_is_bits[13], phase_kernel_raw_is_bits[13];
static uint64_t raw_is_masks[8192], kernel_raw_is_masks[8192];
static uint64_t phase_raw_is_masks[8192], phase_kernel_raw_is_masks[8192];

static uint64_t user_rw_entry[MAXV], user_rw_classified[MAXV];
static uint64_t user_rw_return[MAXV], user_rw_class[64];
static uint64_t phase_user_rw_entry[MAXV], phase_user_rw_classified[MAXV];
static uint64_t phase_user_rw_return[MAXV], phase_user_rw_class[64];
static uint64_t tlb_refill[MAXV], tlb_refill_break[MAXV];
static uint64_t phase_tlb_refill[MAXV], phase_tlb_refill_break[MAXV];

static uint16_t pending_kernel_estat[MAXV];
static uint8_t marker_inflight[MAXV];
static uint8_t user_rw_inflight[MAXV];
static uint64_t pending_context[MAXV];
static uint64_t pending_syscall_nr[MAXV];
static uint64_t observed_syscall_opcode_sequence[MAXV];
static uint64_t syscall_without_opcode;
static uint64_t user_entry_sequence[MAXV];

struct rmeta_vcpu_context {
    uint64_t token;
    uint64_t file_id;
    uint64_t base;
    uint64_t length;
    uint8_t active;
    uint8_t touching;
};

struct rmeta_page_key {
    uint64_t token;
    uint64_t file_id;
    uint64_t page;
};

struct rmeta_page_record {
    struct rmeta_page_key key;
    uint64_t va_page;
    uint64_t pa_page;
    uint64_t accesses;
    unsigned int first_vcpu;
};

static struct rmeta_vcpu_context rmeta_context[MAXV];
static GHashTable *rmeta_pages;
static GPtrArray *rmeta_page_records;
static GMutex rmeta_lock;
static uint64_t rmeta_map_begin, rmeta_touch_begin, rmeta_touch_end;
static uint64_t rmeta_unmap_done, rmeta_worker_done, rmeta_mem_accesses;
static uint64_t rmeta_no_hwaddr, rmeta_io_hwaddr, rmeta_protocol_errors;
static uint64_t rmeta_rustc_begin, rmeta_rustc_end, rmeta_rustc_active;
static uint64_t rmeta_overlap_pages;
static uint64_t rmeta_post_phase_accesses;

struct trap_record {
    uint64_t context;
    uint64_t kernel_at_entry;
    uint64_t entry_sequence;
    uint64_t syscall_nr;
    unsigned int entry_vcpu;
    enum trap_class trap;
    gboolean classified;
    gboolean phase;
};

static GHashTable *trap_records;
static GMutex trap_record_lock;

static struct vcpu_counters phase_begin_counters[MAXV];
static struct vcpu_counters phase_end_counters[MAXV];
static gboolean phase_active, phase_started, phase_completed;
/*
 * Snapshot deltas are suitable for instruction budgets, but they cannot
 * prove multi-counter relationships while the other vCPUs are still
 * executing.  Fault-around therefore has a dedicated phase latch: membership
 * is sampled once at function entry and every relevant instruction in that
 * invocation follows the same decision, even if BEGIN/END races another CPU.
 */
struct fault_around_pending {
    uint64_t values[SP_COUNT];
    uint8_t active;
    uint8_t phase;
};
static struct fault_around_pending fault_around_pending[MAXV];
static uint64_t global_fa_exact[SP_COUNT];
static uint64_t phase_fa_exact[SP_COUNT];
static uint64_t fault_around_overwrites;
static uint8_t phase_user_latched[MAXV];
static uint8_t phase_kernel_latched[MAXV];
static uint8_t phase_user_rw_latched[MAXV];
struct tlb_refill_pending {
    uint64_t lddir;
    uint64_t ldpte;
    uint8_t active;
    uint8_t phase;
};
static struct tlb_refill_pending tlb_refill_pending[MAXV];
static uint64_t tlb_refill_overwrites;
static uint64_t phase_refill_tlbfill;
static uint64_t phase_refill_lddir;
static uint64_t phase_refill_ldpte;
static uint64_t phase_write_calls, phase_write_bytes, phase_write_ignored;
static uint64_t phase_write_lookalikes;
static uint64_t phase_write_read_failures, phase_write_begin_hits;
static uint64_t phase_write_end_hits, phase_write_end_success_hits;
static uint64_t phase_write_end_failure_hits;
static uint64_t phase_write_begin_length, phase_write_end_length;
static unsigned int phase_write_begin_vcpu = UINT32_MAX;
static unsigned int phase_write_end_vcpu = UINT32_MAX;
static GByteArray *phase_write_scratch[MAXV];

static struct qemu_plugin_register *regs[32];
static struct qemu_plugin_register *reg_badv;
static GByteArray *register_scratch[MAXV];
static gsize registers_ready;

static uint64_t TC, TC_END, TU, TU_CONTEXT;
static uint64_t TK, TK_END, TK_SNAPSHOT, TK_READY;
static uint64_t TR, ESTAT_HOOK, CPY, SET, MOV;
static unsigned int ESTAT_REG = UINT32_MAX;
static uint64_t USER_RW, USER_RW_ESTAT, USER_RW_RETURN;
static uint64_t TLB_FILL, TLB_FILL_END, TLB_BREAK, TLB_BREAK_END;
static uint64_t TLB_FILL_PHYS, TLB_FILL_END_PHYS;
static uint64_t TLB_BREAK_PHYS, TLB_BREAK_END_PHYS;
static unsigned int trap_common_steps, kernel_trap_steps;
static uint64_t PA_MASK;
static uint64_t KBASE, FA, FA_END, FA_RETURN;

static GPtrArray *kernel_tbs;
static GHashTable *memcpy_callers[MAXV], *memset_callers[MAXV];
static GHashTable *memmove_callers[MAXV];
static GMutex aggregate_lock;

static const uint64_t prologue_sample_threshold[PROLOGUE_SAMPLES] = {
    1, 256, 65536, 1048576, 16777216
};

struct prologue_sample {
    uint64_t sp;
    uint64_t badv;
    uint64_t ra;
    uint64_t fp;
    uint64_t prmd;
    uint64_t era;
    uint8_t entry_valid;
    uint8_t csrs_valid;
};

static struct prologue_sample prologue_samples[MAXV][PROLOGUE_SAMPLES];

static qemu_plugin_u64 counter_at(size_t offset)
{
    qemu_plugin_u64 result = { counters, offset };
    return result;
}

static uint64_t counter_get(unsigned int vcpu, size_t offset)
{
    return qemu_plugin_u64_get(counter_at(offset), vcpu);
}

static uint64_t current_kernel_insns(unsigned int vcpu)
{
    return counter_get(vcpu, offsetof(struct vcpu_counters, kernel_insns));
}

static void snapshot_counters(struct vcpu_counters destination[MAXV])
{
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        if (!(vcpu_seen & (1u << vcpu))) {
            continue;
        }
        uint64_t *values = (uint64_t *)&destination[vcpu];
        for (size_t i = 0; i < sizeof(struct vcpu_counters) / sizeof(uint64_t);
             ++i) {
            values[i] = counter_get(vcpu, i * sizeof(uint64_t));
        }
    }
}

static void snapshot_hot_blocks(gboolean begin)
{
    g_mutex_lock(&aggregate_lock);
    for (guint i = 0; i < kernel_tbs->len; ++i) {
        struct tb_info *tb = g_ptr_array_index(kernel_tbs, i);
        uint64_t value = qemu_plugin_u64_sum(
            qemu_plugin_scoreboard_u64(tb->executed));
        if (begin) {
            tb->phase_begin_insns = value;
        } else {
            tb->phase_end_insns = value;
        }
    }
    g_mutex_unlock(&aggregate_lock);
}

static void begin_phase(void)
{
    if (__atomic_exchange_n(&phase_started, TRUE, __ATOMIC_ACQ_REL)) {
        return;
    }
    snapshot_counters(phase_begin_counters);
    snapshot_hot_blocks(TRUE);
    __atomic_store_n(&phase_active, TRUE, __ATOMIC_RELEASE);
}

static void end_phase(void)
{
    if (!__atomic_load_n(&phase_started, __ATOMIC_ACQUIRE) ||
        __atomic_exchange_n(&phase_completed, TRUE, __ATOMIC_ACQ_REL)) {
        return;
    }
    __atomic_store_n(&phase_active, FALSE, __ATOMIC_RELEASE);
    snapshot_counters(phase_end_counters);
    snapshot_hot_blocks(FALSE);
}

static gboolean phase_is_active(void)
{
    return __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE);
}

static void phase_fa_entry_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) {
        return;
    }
    struct fault_around_pending *pending =
        &fault_around_pending[vcpu];
    if (pending->active) {
        __atomic_fetch_add(
            &fault_around_overwrites, 1, __ATOMIC_RELAXED);
    }
    memset(pending->values, 0, sizeof(pending->values));
    pending->values[SP_FA_ENTRY] = 1;
    pending->phase = phase_is_active() ? 1 : 0;
    pending->active = 1;
}

static void phase_fa_operation_exec(unsigned int vcpu, void *opaque)
{
    unsigned int operation = (unsigned int)(uintptr_t)opaque;
    if (vcpu >= MAXV ||
        operation < SP_FA_INVTLB_OP0 || operation > SP_FA_DBAR_OTHER) {
        return;
    }
    struct fault_around_pending *pending =
        &fault_around_pending[vcpu];
    if (pending->active) {
        ++pending->values[operation];
    }
}

static void phase_fa_return_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) {
        return;
    }
    struct fault_around_pending *pending =
        &fault_around_pending[vcpu];
    if (!pending->active) {
        return;
    }
    for (unsigned int operation = SP_FA_ENTRY;
         operation <= SP_FA_DBAR_OTHER; ++operation) {
        uint64_t value = pending->values[operation];
        if (!value) {
            continue;
        }
        __atomic_fetch_add(
            &global_fa_exact[operation], value, __ATOMIC_RELAXED);
        if (pending->phase) {
            __atomic_fetch_add(
                &phase_fa_exact[operation], value, __ATOMIC_RELAXED);
        }
    }
    pending->active = 0;
    pending->phase = 0;
}

static void phase_refill_operation_exec(unsigned int vcpu, void *opaque)
{
    unsigned int operation = (unsigned int)(uintptr_t)opaque;
    if (vcpu >= MAXV) {
        return;
    }
    struct tlb_refill_pending *pending = &tlb_refill_pending[vcpu];
    if (!pending->active) {
        return;
    }
    switch (operation) {
    case SP_TLBFILL:
        ++tlb_refill[vcpu];
        if (pending->phase) {
            ++phase_tlb_refill[vcpu];
            __atomic_fetch_add(
                &phase_refill_tlbfill, 1, __ATOMIC_RELAXED);
            __atomic_fetch_add(
                &phase_refill_lddir, pending->lddir,
                __ATOMIC_RELAXED);
            __atomic_fetch_add(
                &phase_refill_ldpte, pending->ldpte,
                __ATOMIC_RELAXED);
        }
        pending->active = 0;
        pending->phase = 0;
        break;
    case SP_LDDIR:
        ++pending->lddir;
        break;
    case SP_LDPTE:
        ++pending->ldpte;
        break;
    default:
        break;
    }
}

static void record_raw_estat(uint64_t estat, gboolean kernel, gboolean phase)
{
    unsigned int ecode = (estat >> 16) & 0x3f;
    unsigned int mask = estat & 0x1fff;
    uint64_t *ecode_table = kernel ? kernel_raw_ecode : raw_ecode;
    uint64_t *bit_table = kernel ? kernel_raw_is_bits : raw_is_bits;
    uint64_t *mask_table = kernel ? kernel_raw_is_masks : raw_is_masks;
    __atomic_fetch_add(&ecode_table[ecode], 1, __ATOMIC_RELAXED);
    if (ecode == 0) {
        __atomic_fetch_add(&mask_table[mask], 1, __ATOMIC_RELAXED);
        for (unsigned int bit = 0; bit < 13; ++bit) {
            if (mask & (1u << bit)) {
                __atomic_fetch_add(&bit_table[bit], 1, __ATOMIC_RELAXED);
            }
        }
    }
    if (phase) {
        ecode_table = kernel ? phase_kernel_raw_ecode : phase_raw_ecode;
        bit_table = kernel ? phase_kernel_raw_is_bits : phase_raw_is_bits;
        mask_table = kernel ? phase_kernel_raw_is_masks : phase_raw_is_masks;
        __atomic_fetch_add(&ecode_table[ecode], 1, __ATOMIC_RELAXED);
        if (ecode == 0) {
            __atomic_fetch_add(&mask_table[mask], 1, __ATOMIC_RELAXED);
            for (unsigned int bit = 0; bit < 13; ++bit) {
                if (mask & (1u << bit)) {
                    __atomic_fetch_add(&bit_table[bit], 1, __ATOMIC_RELAXED);
                }
            }
        }
    }
}

static void init_registers(qemu_plugin_id_t id, unsigned int vcpu_index)
{
    (void)id;
    if (vcpu_index < MAXV) {
        __atomic_fetch_or(&vcpu_seen, 1u << vcpu_index, __ATOMIC_RELAXED);
        register_scratch[vcpu_index] = g_byte_array_sized_new(sizeof(uint64_t));
        phase_write_scratch[vcpu_index] = g_byte_array_sized_new(512);
        memcpy_callers[vcpu_index] = g_hash_table_new(NULL, NULL);
        memset_callers[vcpu_index] = g_hash_table_new(NULL, NULL);
        memmove_callers[vcpu_index] = g_hash_table_new(NULL, NULL);
    }
    if (g_once_init_enter(&registers_ready)) {
        GArray *available = qemu_plugin_get_registers();
        if (available) {
            for (guint i = 0; i < available->len; ++i) {
                qemu_plugin_reg_descriptor *descriptor =
                    &g_array_index(
                        available, qemu_plugin_reg_descriptor, i);
                if (!descriptor->name) {
                    continue;
                }
                if (!strcmp(descriptor->name, "badv")) {
                    reg_badv = descriptor->handle;
                    continue;
                }
                if (descriptor->name[0] != 'r') continue;
                char *end = NULL;
                unsigned long index =
                    strtoul(descriptor->name + 1, &end, 10);
                if (end && *end == '\0' && index < G_N_ELEMENTS(regs)) {
                    regs[index] = descriptor->handle;
                }
            }
            g_array_free(available, TRUE);
        }
        g_once_init_leave(&registers_ready, 1);
    }

    static const unsigned int required_gprs[] = {
        1, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 22
    };
    for (size_t i = 0; i < G_N_ELEMENTS(required_gprs); ++i) {
        unsigned int reg = required_gprs[i];
        if (!regs[reg]) {
            fprintf(stderr, "la_phase1: QEMU register r%u is unavailable\n",
                    reg);
            abort();
        }
    }
    if (ESTAT_REG >= G_N_ELEMENTS(regs) || !regs[ESTAT_REG]) {
        fprintf(stderr, "la_phase1: ELF-selected ESTAT GPR r%u is unavailable\n",
                ESTAT_REG);
        abort();
    }
    if (!reg_badv) {
        fprintf(stderr, "la_phase1: QEMU badv CSR register is unavailable\n");
        abort();
    }
}

static uint64_t read_handle(
    unsigned int vcpu, struct qemu_plugin_register *handle)
{
    if (vcpu >= MAXV || !handle || !register_scratch[vcpu]) {
        return 0;
    }
    GByteArray *bytes = register_scratch[vcpu];
    g_byte_array_set_size(bytes, 0);
    qemu_plugin_read_register(handle, bytes);
    uint64_t value = 0;
    if (bytes->len >= sizeof(value)) {
        memcpy(&value, bytes->data, sizeof(value));
    } else if (bytes->len) {
        memcpy(&value, bytes->data, bytes->len);
    }
    return value;
}

static uint64_t read_reg(unsigned int vcpu, unsigned int index)
{
    if (index >= G_N_ELEMENTS(regs)) return 0;
    return read_handle(vcpu, regs[index]);
}

static gboolean contains_exact_line(const char *haystack,
                                    size_t haystack_length,
                                    const char *expected)
{
    size_t expected_length = strlen(expected);
    size_t line_start = 0;
    while (line_start < haystack_length) {
        const char *newline = memchr(
            haystack + line_start, '\n', haystack_length - line_start);
        if (!newline) {
            return FALSE;
        }
        size_t line_length =
            (size_t)(newline - (haystack + line_start));
        if (line_length == expected_length &&
            !memcmp(haystack + line_start, expected, expected_length)) {
            return TRUE;
        }
        line_start += line_length + 1;
    }
    return FALSE;
}

static gboolean contains_build_result_line(const char *haystack,
                                           size_t haystack_length,
                                           gboolean *success)
{
    enum { MAX_RESULT_LINE = 511 };
    size_t line_start = 0;
    while (line_start < haystack_length) {
        const char *newline = memchr(
            haystack + line_start, '\n', haystack_length - line_start);
        if (!newline) {
            return FALSE;
        }
        size_t line_length =
            (size_t)(newline - (haystack + line_start));
        if (line_length <= MAX_RESULT_LINE) {
            char line[MAX_RESULT_LINE + 1];
            memcpy(line, haystack + line_start, line_length);
            line[line_length] = '\0';
            double elapsed = 0.0;
            unsigned int cores = 0, rc = 0;
            uint64_t bytes = 0;
            char arch[64] = {0};
            int used = -1;
            int fields = sscanf(
                line,
                "BUILDSTORM_COMPILE mode=multi ok=true "
                "elapsed_s=%lf cores=%u bytes=%" SCNu64
                " arch=%63[abcdefghijklmnopqrstuvwxyz"
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-]%n",
                &elapsed, &cores, &bytes, arch, &used);
            if (fields == 4 && used == (int)line_length &&
                elapsed >= 0.0 && cores > 0 && arch[0]) {
                *success = TRUE;
                return TRUE;
            }
            used = -1;
            fields = sscanf(
                line,
                "BUILDSTORM_COMPILE mode=multi ok=false "
                "rc=%u elapsed_s=%lf cores=%u bytes=%" SCNu64
                " arch=%63[abcdefghijklmnopqrstuvwxyz"
                "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-]%n",
                &rc, &elapsed, &cores, &bytes, arch, &used);
            if (fields == 5 && used == (int)line_length &&
                elapsed >= 0.0 && cores > 0 && arch[0]) {
                *success = FALSE;
                return TRUE;
            }
        }
        line_start += line_length + 1;
    }
    return FALSE;
}

/*
 * The warm master was written by the guest and must not be reopened with
 * debugfs merely to add Phase2 markers.  In autowrite mode, reuse the exact
 * boundary lines already emitted by the installed buildstorm script.  The
 * callback runs at the guest write(2) trap before the kernel consumes the
 * buffer, so qemu_plugin_read_memory_vaddr observes the calling address space.
 *
 * Boundary writes are short shell echo lines.  Ignore large compiler output
 * writes instead of copying them into the plugin.  A preflight asserts each
 * exact marker is one accepted write; cross-process stream reconstruction
 * would otherwise be both ambiguous and unnecessary.
 */
static void phase_write_boundary(unsigned int vcpu, uint64_t fd,
                                 uint64_t address, uint64_t length)
{
    static const char begin_line[] = "BUILDSTORM_BEGIN mode=multi";
    static const char generic_begin_line[] = "RYOS_PLUGIN_WINDOW_BEGIN";
    static const char generic_end_ok_line[] = "RYOS_PLUGIN_WINDOW_END_OK";
    static const char generic_end_fail_line[] = "RYOS_PLUGIN_WINDOW_END_FAIL";
    enum { MAX_BOUNDARY_WRITE = 512 };

    if (!phase_from_write || vcpu >= MAXV || fd != 1 ||
        __atomic_load_n(&phase_completed, __ATOMIC_ACQUIRE)) {
        return;
    }
    __atomic_fetch_add(&phase_write_calls, 1, __ATOMIC_RELAXED);
    if (length == 0 || length > MAX_BOUNDARY_WRITE ||
        !phase_write_scratch[vcpu]) {
        __atomic_fetch_add(&phase_write_ignored, 1, __ATOMIC_RELAXED);
        return;
    }

    GByteArray *scratch = phase_write_scratch[vcpu];
    g_byte_array_set_size(scratch, 0);
    if (!qemu_plugin_read_memory_vaddr(address, scratch, length) ||
        scratch->len != length) {
        __atomic_fetch_add(
            &phase_write_read_failures, 1, __ATOMIC_RELAXED);
        return;
    }
    __atomic_fetch_add(&phase_write_bytes, length, __ATOMIC_RELAXED);

    gboolean exact_begin =
        contains_exact_line(
            (const char *)scratch->data, scratch->len, begin_line) ||
        contains_exact_line(
            (const char *)scratch->data, scratch->len,
            generic_begin_line);
    gboolean end_success = FALSE;
    gboolean exact_end = contains_build_result_line(
        (const char *)scratch->data, scratch->len, &end_success);
    if (!exact_end && contains_exact_line(
            (const char *)scratch->data, scratch->len,
            generic_end_ok_line)) {
        exact_end = TRUE;
        end_success = TRUE;
    }
    if (!exact_end && contains_exact_line(
            (const char *)scratch->data, scratch->len,
            generic_end_fail_line)) {
        exact_end = TRUE;
        end_success = FALSE;
    }
    gboolean mentions_boundary =
        g_strstr_len(
            (const char *)scratch->data, scratch->len,
            "BUILDSTORM_BEGIN") != NULL ||
        g_strstr_len(
            (const char *)scratch->data, scratch->len,
            "BUILDSTORM_COMPILE") != NULL ||
        g_strstr_len(
            (const char *)scratch->data, scratch->len,
            "RYOS_PLUGIN_WINDOW_") != NULL;
    if (mentions_boundary && !exact_begin && !exact_end) {
        __atomic_fetch_add(
            &phase_write_lookalikes, 1, __ATOMIC_RELAXED);
    }

    if (!__atomic_load_n(&phase_started, __ATOMIC_ACQUIRE) &&
        exact_begin) {
        __atomic_fetch_add(&phase_write_begin_hits, 1, __ATOMIC_RELAXED);
        __atomic_store_n(
            &phase_write_begin_vcpu, vcpu, __ATOMIC_RELAXED);
        __atomic_store_n(
            &phase_write_begin_length, length, __ATOMIC_RELAXED);
        begin_phase();
    }
    if (__atomic_load_n(&phase_started, __ATOMIC_ACQUIRE) &&
        !__atomic_load_n(&phase_completed, __ATOMIC_ACQUIRE) &&
        exact_end) {
        __atomic_fetch_add(&phase_write_end_hits, 1, __ATOMIC_RELAXED);
        if (end_success) {
            __atomic_fetch_add(
                &phase_write_end_success_hits, 1, __ATOMIC_RELAXED);
        }
        if (!end_success) {
            __atomic_fetch_add(
                &phase_write_end_failure_hits, 1, __ATOMIC_RELAXED);
        }
        __atomic_store_n(
            &phase_write_end_vcpu, vcpu, __ATOMIC_RELAXED);
        __atomic_store_n(
            &phase_write_end_length, length, __ATOMIC_RELAXED);
        end_phase();
    }
}

static void sample_prologue_entry(unsigned int vcpu, void *opaque)
{
    unsigned int slot = (unsigned int)(uintptr_t)opaque;
    if (vcpu >= MAXV || slot >= PROLOGUE_SAMPLES) return;
    struct prologue_sample *sample = &prologue_samples[vcpu][slot];
    sample->sp = read_reg(vcpu, 3);
    sample->badv = read_handle(vcpu, reg_badv);
    sample->ra = read_reg(vcpu, 1);
    sample->fp = read_reg(vcpu, 22);
    sample->entry_valid = 1;
}

static void sample_prologue_csrs(unsigned int vcpu, void *opaque)
{
    unsigned int slot = (unsigned int)(uintptr_t)opaque;
    if (vcpu >= MAXV || slot >= PROLOGUE_SAMPLES) return;
    struct prologue_sample *sample = &prologue_samples[vcpu][slot];
    sample->prmd = read_reg(vcpu, 12);
    sample->era = read_reg(vcpu, 13);
    sample->csrs_valid = 1;
}

static void add_bytes(GHashTable *table, uint64_t caller, uint64_t bytes)
{
    if (!table) {
        return;
    }
    uint64_t old = (uint64_t)(uintptr_t)g_hash_table_lookup(
        table, (gpointer)(uintptr_t)caller);
    g_hash_table_insert(table, (gpointer)(uintptr_t)caller,
                        (gpointer)(uintptr_t)(old + bytes));
}

static void memcpy_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu < MAXV && __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE)) {
        add_bytes(memcpy_callers[vcpu], read_reg(vcpu, 1), read_reg(vcpu, 6));
    }
}

static void memset_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu < MAXV && __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE)) {
        add_bytes(memset_callers[vcpu], read_reg(vcpu, 1), read_reg(vcpu, 6));
    }
}

static void memmove_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu < MAXV && __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE)) {
        add_bytes(memmove_callers[vcpu], read_reg(vcpu, 1), read_reg(vcpu, 6));
    }
}

static enum trap_class classify_estat(uint64_t estat)
{
    unsigned int ecode = (estat >> 16) & 0x3f;
    unsigned int interrupt_status = estat & 0x1fff;
    if (ecode == 0) {
        if (interrupt_status & (1u << 12)) return TC_IPI;
        if (interrupt_status & (1u << 11)) return TC_TIMER;
        if (interrupt_status & (1u << 10)) return TC_PMI;
        if (interrupt_status & 0x3fcu) return TC_EXTERNAL;
        if (interrupt_status & 0x3u) return TC_SOFT;
        return TC_OTHER;
    }
    switch (ecode) {
    case 0x1: return TC_PF_LOAD;
    case 0x2: return TC_PF_STORE;
    case 0x3: return TC_PF_FETCH;
    case 0x4: return TC_PF_STORE;
    case 0x5: return TC_PF_LOAD;
    case 0x6: return TC_PF_FETCH;
    case 0x7: return TC_PRIVILEGE;
    case 0x8: return TC_ADDRESS;
    case 0x9: return TC_ALIGN;
    case 0xa: return TC_BOUNDS;
    case 0xb: return TC_SYSCALL;
    case 0xc: return TC_BREAK;
    case 0xd: return TC_ILLEGAL;
    case 0xe: return TC_PRIVILEGE;
    case 0xf: return TC_FPD;
    case 0x10: return TC_SXD;
    case 0x11: return TC_ASXD;
    default: return TC_OTHER;
    }
}

static guint rmeta_key_hash(gconstpointer opaque)
{
    const struct rmeta_page_key *key = opaque;
    uint64_t mixed = key->token;
    mixed ^= key->file_id * UINT64_C(0x9e3779b97f4a7c15);
    mixed ^= key->page * UINT64_C(0xbf58476d1ce4e5b9);
    mixed ^= mixed >> 32;
    return (guint)mixed;
}

static gboolean rmeta_key_equal(gconstpointer left, gconstpointer right)
{
    const struct rmeta_page_key *a = left;
    const struct rmeta_page_key *b = right;
    return a->token == b->token &&
           a->file_id == b->file_id &&
           a->page == b->page;
}

static void rmeta_memory_access(unsigned int vcpu,
                                qemu_plugin_meminfo_t meminfo,
                                uint64_t vaddr, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) {
        return;
    }
    if (!phase_is_active()) {
        if (__atomic_load_n(&phase_completed, __ATOMIC_ACQUIRE)) {
            __atomic_fetch_add(
                &rmeta_post_phase_accesses, 1, __ATOMIC_RELAXED);
        }
        return;
    }
    struct rmeta_vcpu_context context = rmeta_context[vcpu];
    if (!context.active || !context.touching ||
        context.length > UINT64_MAX - context.base ||
        vaddr < context.base ||
        vaddr >= context.base + context.length) {
        __atomic_fetch_add(&rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        return;
    }
    struct qemu_plugin_hwaddr *hwaddr =
        qemu_plugin_get_hwaddr(meminfo, vaddr);
    if (!hwaddr) {
        __atomic_fetch_add(&rmeta_no_hwaddr, 1, __ATOMIC_RELAXED);
        return;
    }
    if (qemu_plugin_hwaddr_is_io(hwaddr)) {
        __atomic_fetch_add(&rmeta_io_hwaddr, 1, __ATOMIC_RELAXED);
        return;
    }
    uint64_t page = (vaddr - context.base) / RMETA_PAGE_SIZE;
    uint64_t va_page = vaddr & ~(RMETA_PAGE_SIZE - 1);
    uint64_t pa_page =
        qemu_plugin_hwaddr_phys_addr(hwaddr) & ~(RMETA_PAGE_SIZE - 1);
    struct rmeta_page_key lookup = {
        .token = context.token,
        .file_id = context.file_id,
        .page = page,
    };

    g_mutex_lock(&rmeta_lock);
    struct rmeta_page_record *record =
        g_hash_table_lookup(rmeta_pages, &lookup);
    if (!record) {
        struct rmeta_page_key *key = g_new(struct rmeta_page_key, 1);
        *key = lookup;
        record = g_new0(struct rmeta_page_record, 1);
        record->key = lookup;
        record->va_page = va_page;
        record->pa_page = pa_page;
        record->first_vcpu = vcpu;
        g_hash_table_insert(rmeta_pages, key, record);
        g_ptr_array_add(rmeta_page_records, record);
    } else if (record->va_page != va_page ||
               record->pa_page != pa_page ||
               record->first_vcpu != vcpu) {
        __atomic_fetch_add(&rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
    }
    record->accesses++;
    g_mutex_unlock(&rmeta_lock);
    __atomic_fetch_add(&rmeta_mem_accesses, 1, __ATOMIC_RELAXED);
    if (__atomic_load_n(&rmeta_rustc_active, __ATOMIC_ACQUIRE) != 0) {
        __atomic_fetch_add(&rmeta_overlap_pages, 1, __ATOMIC_RELAXED);
    }
}

static void rmeta_marker(unsigned int vcpu, uint64_t event)
{
    uint64_t token = read_reg(vcpu, 6);
    uint64_t file_id = read_reg(vcpu, 7);
    uint64_t value0 = read_reg(vcpu, 8);
    uint64_t value1 = read_reg(vcpu, 9);
    struct rmeta_vcpu_context *context = &rmeta_context[vcpu];
    switch (event) {
    case RMETA_RUSTC_BEGIN: {
        if (token >= 8) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
            break;
        }
        uint64_t bit = UINT64_C(1) << token;
        uint64_t previous = __atomic_fetch_or(
            &rmeta_rustc_active, bit, __ATOMIC_ACQ_REL);
        if (previous & bit) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        }
        __atomic_fetch_add(&rmeta_rustc_begin, 1, __ATOMIC_RELAXED);
        break;
    }
    case RMETA_RUSTC_END: {
        if (token >= 8) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
            break;
        }
        uint64_t bit = UINT64_C(1) << token;
        uint64_t previous = __atomic_fetch_and(
            &rmeta_rustc_active, ~bit, __ATOMIC_ACQ_REL);
        if (!(previous & bit)) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        }
        __atomic_fetch_add(&rmeta_rustc_end, 1, __ATOMIC_RELAXED);
        break;
    }
    case RMETA_MAP_BEGIN:
        if (context->active || !value1 ||
            value1 > UINT64_MAX - value0 ||
            (value0 & (RMETA_PAGE_SIZE - 1)) != 0) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        }
        context->token = token;
        context->file_id = file_id;
        context->base = value0;
        context->length = value1;
        context->active = 1;
        context->touching = 0;
        __atomic_fetch_add(&rmeta_map_begin, 1, __ATOMIC_RELAXED);
        break;
    case RMETA_TOUCH_BEGIN:
        if (!context->active || context->touching ||
            context->token != token || context->file_id != file_id ||
            context->base != value0 || context->length < value1) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        }
        context->touching = 1;
        __atomic_fetch_add(&rmeta_touch_begin, 1, __ATOMIC_RELAXED);
        break;
    case RMETA_TOUCH_END:
        if (!context->active || !context->touching ||
            context->token != token || context->file_id != file_id ||
            value0 != value1) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        }
        context->touching = 0;
        __atomic_fetch_add(&rmeta_touch_end, 1, __ATOMIC_RELAXED);
        break;
    case RMETA_UNMAP_DONE:
        if (!context->active || context->touching ||
            context->token != token || context->file_id != file_id ||
            context->base != value0 || context->length != value1) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        }
        memset(context, 0, sizeof(*context));
        __atomic_fetch_add(&rmeta_unmap_done, 1, __ATOMIC_RELAXED);
        break;
    case RMETA_WORKER_DONE:
        if (context->active || context->touching) {
            __atomic_fetch_add(
                &rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        }
        __atomic_fetch_add(&rmeta_worker_done, 1, __ATOMIC_RELAXED);
        break;
    default:
        __atomic_fetch_add(&rmeta_protocol_errors, 1, __ATOMIC_RELAXED);
        break;
    }
}

static void user_trap_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) {
        return;
    }

    uint64_t syscall_sequence = counter_get(
        vcpu, offsetof(struct vcpu_counters, syscall_opcode_sequence));
    gboolean is_syscall =
        syscall_sequence != observed_syscall_opcode_sequence[vcpu];
    if (is_syscall) {
        observed_syscall_opcode_sequence[vcpu] = syscall_sequence;
    }
    uint64_t syscall_nr =
        is_syscall ? read_reg(vcpu, 11) : UINT64_MAX; /* LoongArch a7 */
    if (is_syscall && syscall_nr == NR_GETPID &&
        read_reg(vcpu, 4) == MARKER_MAGIC) {
        uint64_t command = read_reg(vcpu, 5);
        marker_inflight[vcpu] = 1;
        __atomic_fetch_add(&marker_syscalls, 1, __ATOMIC_RELAXED);
        if (command == MARKER_BEGIN) {
            begin_phase();
        } else if (command == MARKER_END) {
            end_phase();
        } else {
            rmeta_marker(vcpu, command);
        }
        return;
    }
    if (is_syscall && syscall_nr == NR_WRITE) {
        phase_write_boundary(
            vcpu, read_reg(vcpu, 4), read_reg(vcpu, 5),
            read_reg(vcpu, 6));
    }

    gboolean phase = phase_is_active();
    phase_user_latched[vcpu] = phase ? 1 : 0;
    ++trap_user[vcpu];
    if (phase) {
        ++phase_trap_user[vcpu];
    }
    pending_syscall_nr[vcpu] = syscall_nr;
}

static void user_context_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV || marker_inflight[vcpu]) {
        return;
    }
    uint64_t context = read_reg(vcpu, 3); /* sp after csrwr sp, KSAVE_CTX */
    if (!context) {
        return;
    }
    struct trap_record *record = g_new0(struct trap_record, 1);
    record->context = context;
    record->kernel_at_entry = current_kernel_insns(vcpu);
    record->entry_sequence = ++user_entry_sequence[vcpu];
    record->syscall_nr = pending_syscall_nr[vcpu];
    record->entry_vcpu = vcpu;
    record->trap = TC_OTHER;
    record->phase = phase_user_latched[vcpu] != 0;

    g_mutex_lock(&trap_record_lock);
    if (g_hash_table_contains(trap_records, (gpointer)(uintptr_t)context)) {
        ++context_overwrites;
    }
    g_hash_table_replace(
        trap_records, (gpointer)(uintptr_t)context, record);
    g_mutex_unlock(&trap_record_lock);
    pending_context[vcpu] = context;
}

static void kernel_handler_enter_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu < MAXV) {
        gboolean phase = phase_is_active();
        phase_kernel_latched[vcpu] = phase ? 1 : 0;
        ++kernel_handler_entry[vcpu];
        if (phase) {
            ++phase_kernel_handler_entry[vcpu];
        }
        ++pending_kernel_estat[vcpu];
    }
}

static void estat_ready_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) {
        return;
    }
    if (pending_kernel_estat[vcpu]) {
        --pending_kernel_estat[vcpu];
        __atomic_fetch_add(&kernel_estat_samples, 1, __ATOMIC_RELAXED);
        uint64_t estat = read_reg(vcpu, ESTAT_REG);
        gboolean phase = phase_kernel_latched[vcpu] != 0;
        enum trap_class trap = classify_estat(estat);
        __atomic_fetch_add(&kernel_trap_count[trap], 1, __ATOMIC_RELAXED);
        if (phase) {
            __atomic_fetch_add(
                &phase_kernel_trap_count[trap], 1, __ATOMIC_RELAXED);
        }
        record_raw_estat(estat, TRUE, phase);
        return;
    }
    if (marker_inflight[vcpu]) {
        __atomic_fetch_add(&marker_estat, 1, __ATOMIC_RELAXED);
        return;
    }
    __atomic_fetch_add(&estat_samples, 1, __ATOMIC_RELAXED);
    uint64_t context = pending_context[vcpu];
    pending_context[vcpu] = 0;
    if (!context) {
        __atomic_fetch_add(&estat_without_user_entry, 1, __ATOMIC_RELAXED);
        return;
    }
    uint64_t estat = read_reg(vcpu, ESTAT_REG);
    enum trap_class trap = classify_estat(estat);
    gboolean phase = FALSE;
    g_mutex_lock(&trap_record_lock);
    struct trap_record *phase_record = g_hash_table_lookup(
        trap_records, (gpointer)(uintptr_t)context);
    if (phase_record) {
        phase = phase_record->phase;
    }
    g_mutex_unlock(&trap_record_lock);
    __atomic_fetch_add(&trap_count[trap], 1, __ATOMIC_RELAXED);
    if (phase) {
        __atomic_fetch_add(&phase_trap_count[trap], 1, __ATOMIC_RELAXED);
    }
    record_raw_estat(estat, FALSE, phase);

    g_mutex_lock(&trap_record_lock);
    struct trap_record *record = g_hash_table_lookup(
        trap_records, (gpointer)(uintptr_t)context);
    if (record) {
        record->trap = trap;
        record->classified = TRUE;
    }
    g_mutex_unlock(&trap_record_lock);

    if (trap == TC_SYSCALL) {
        uint64_t number = pending_syscall_nr[vcpu];
        if (number == UINT64_MAX) {
            __atomic_fetch_add(
                &syscall_without_opcode, 1, __ATOMIC_RELAXED);
        }
        if (number < NSYS) {
            __atomic_fetch_add(&syscall_count[number], 1, __ATOMIC_RELAXED);
            if (phase) {
                __atomic_fetch_add(
                    &phase_syscall_count[number], 1, __ATOMIC_RELAXED);
            }
        } else {
            __atomic_fetch_add(&unknown_syscalls, 1, __ATOMIC_RELAXED);
        }
    }
}

static void restore_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) {
        return;
    }
    if (marker_inflight[vcpu]) {
        marker_inflight[vcpu] = 0;
        __atomic_fetch_add(&marker_restore, 1, __ATOMIC_RELAXED);
        return;
    }
    uint64_t context = read_reg(vcpu, 4); /* __restore a0 */
    struct trap_record copy;
    gboolean found = FALSE;
    g_mutex_lock(&trap_record_lock);
    struct trap_record *record = g_hash_table_lookup(
        trap_records, (gpointer)(uintptr_t)context);
    if (record) {
        copy = *record;
        found = TRUE;
        g_hash_table_remove(trap_records, (gpointer)(uintptr_t)context);
    }
    g_mutex_unlock(&trap_record_lock);
    if (!found) {
        __atomic_fetch_add(&restore_without_pair, 1, __ATOMIC_RELAXED);
        return;
    }
    if (!copy.classified || copy.entry_vcpu != vcpu ||
        copy.entry_sequence != user_entry_sequence[vcpu]) {
        __atomic_fetch_add(
            &async_or_migrated_pairs, 1, __ATOMIC_RELAXED);
        return;
    }
    uint64_t cost = current_kernel_insns(vcpu) - copy.kernel_at_entry;
    enum trap_class trap = copy.trap;
    __atomic_fetch_add(&sync_cost_pairs, 1, __ATOMIC_RELAXED);
    __atomic_fetch_add(&trap_cost[trap], cost, __ATOMIC_RELAXED);
    __atomic_fetch_add(&trap_cost_pairs[trap], 1, __ATOMIC_RELAXED);
    if (copy.phase) {
        __atomic_fetch_add(&phase_trap_cost[trap], cost, __ATOMIC_RELAXED);
        __atomic_fetch_add(
            &phase_trap_cost_pairs[trap], 1, __ATOMIC_RELAXED);
    }
    if (trap == TC_SYSCALL) {
        uint64_t number = copy.syscall_nr;
        if (number < NSYS) {
            __atomic_fetch_add(&syscall_cost[number], cost, __ATOMIC_RELAXED);
            __atomic_fetch_add(
                &syscall_cost_pairs[number], 1, __ATOMIC_RELAXED);
            if (copy.phase) {
                __atomic_fetch_add(
                    &phase_syscall_cost[number], cost, __ATOMIC_RELAXED);
                __atomic_fetch_add(
                    &phase_syscall_cost_pairs[number], 1,
                    __ATOMIC_RELAXED);
            }
        }
    }
}

static void user_rw_entry_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) return;
    gboolean phase = phase_is_active();
    ++user_rw_entry[vcpu];
    user_rw_inflight[vcpu] = 1;
    phase_user_rw_latched[vcpu] = phase ? 1 : 0;
    if (phase) ++phase_user_rw_entry[vcpu];
}

static void user_rw_estat_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV || !user_rw_inflight[vcpu]) return;
    unsigned int ecode = read_reg(vcpu, 5) & 0x3f; /* extracted in a1 */
    ++user_rw_classified[vcpu];
    __atomic_fetch_add(&user_rw_class[ecode], 1, __ATOMIC_RELAXED);
    if (phase_user_rw_latched[vcpu]) {
        ++phase_user_rw_classified[vcpu];
        __atomic_fetch_add(
            &phase_user_rw_class[ecode], 1, __ATOMIC_RELAXED);
    }
}

static void user_rw_return_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV || !user_rw_inflight[vcpu]) return;
    user_rw_inflight[vcpu] = 0;
    ++user_rw_return[vcpu];
    if (phase_user_rw_latched[vcpu]) ++phase_user_rw_return[vcpu];
    phase_user_rw_latched[vcpu] = 0;
}

static void tlb_fill_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) return;
    struct tlb_refill_pending *pending = &tlb_refill_pending[vcpu];
    if (pending->active) {
        __atomic_fetch_add(
            &tlb_refill_overwrites, 1, __ATOMIC_RELAXED);
    }
    pending->lddir = 0;
    pending->ldpte = 0;
    pending->phase = phase_is_active() ? 1 : 0;
    pending->active = 1;
}

static void tlb_break_exec(unsigned int vcpu, void *opaque)
{
    (void)opaque;
    if (vcpu >= MAXV) return;
    struct tlb_refill_pending *pending = &tlb_refill_pending[vcpu];
    if (!pending->active) {
        return;
    }
    ++tlb_refill_break[vcpu];
    ++tlb_refill[vcpu];
    if (pending->phase) {
        ++phase_tlb_refill_break[vcpu];
        ++phase_tlb_refill[vcpu];
        __atomic_fetch_add(
            &phase_refill_lddir, pending->lddir, __ATOMIC_RELAXED);
        __atomic_fetch_add(
            &phase_refill_ldpte, pending->ldpte, __ATOMIC_RELAXED);
    }
    pending->active = 0;
    pending->phase = 0;
}

static void mnemonic_of(const char *disassembly, char *mnemonic, size_t capacity)
{
    size_t i = 0;
    while (disassembly && *disassembly &&
           (*disassembly == ' ' || *disassembly == '\t')) {
        ++disassembly;
    }
    while (disassembly && *disassembly && *disassembly != ' ' &&
           *disassembly != '\t' && i + 1 < capacity) {
        mnemonic[i++] = *disassembly++;
    }
    mnemonic[i] = '\0';
}

static int starts_with(const char *text, const char *prefix)
{
    return strncmp(text, prefix, strlen(prefix)) == 0;
}

static enum insn_class classify_mnemonic(const char *mnemonic)
{
    if (!strcmp(mnemonic, "syscall")) return IC_SYSCALL;
    if (!strcmp(mnemonic, "idle")) return IC_IDLE;
    if (starts_with(mnemonic, "invtlb") || starts_with(mnemonic, "tlb"))
        return IC_TLB;
    if (starts_with(mnemonic, "csr") || starts_with(mnemonic, "iocsr") ||
        !strcmp(mnemonic, "ertn"))
        return IC_CSR;
    if (!strcmp(mnemonic, "dbar") || !strcmp(mnemonic, "ibar"))
        return IC_BARRIER;
    if (starts_with(mnemonic, "am")) return IC_ATOMIC;
    if (!strcmp(mnemonic, "b") || !strcmp(mnemonic, "bl") ||
        !strcmp(mnemonic, "jirl") || starts_with(mnemonic, "beq") ||
        starts_with(mnemonic, "bne") || starts_with(mnemonic, "bge") ||
        starts_with(mnemonic, "blt") || starts_with(mnemonic, "bceq") ||
        starts_with(mnemonic, "bcne"))
        return IC_BRANCH;
    if (mnemonic[0] == 'x' && mnemonic[1] == 'v') return IC_VECTOR;
    if (mnemonic[0] == 'v') return IC_VECTOR;
    if (mnemonic[0] == 'f') return IC_FLOAT;
    if (starts_with(mnemonic, "ld") || starts_with(mnemonic, "ll") ||
        starts_with(mnemonic, "preld"))
        return IC_LOAD;
    if (starts_with(mnemonic, "st") || starts_with(mnemonic, "sc"))
        return IC_STORE;
    return IC_OTHER;
}

static long csr_number(const char *disassembly)
{
    const char *comma = strrchr(disassembly, ',');
    if (!comma) {
        return -1;
    }
    while (*++comma == ' ' || *comma == '\t') {}
    char *end = NULL;
    long value = strtol(comma, &end, 0);
    return end == comma ? -1 : value;
}

static long first_operand_number(const char *disassembly)
{
    if (!disassembly) {
        return -1;
    }
    while (*disassembly && *disassembly != ' ' && *disassembly != '\t') {
        ++disassembly;
    }
    while (*disassembly == ' ' || *disassembly == '\t') {
        ++disassembly;
    }
    char *end = NULL;
    long value = strtol(disassembly, &end, 0);
    return end == disassembly ? -1 : value;
}

static void classify_special(const char *mnemonic, const char *disassembly,
                             uint16_t counts[SP_COUNT])
{
    if (!strcmp(mnemonic, "csrrd")) {
        ++counts[SP_CSR_READ];
        return;
    }
    if (!strcmp(mnemonic, "csrwr") || !strcmp(mnemonic, "csrxchg")) {
        ++counts[SP_CSR_WRITE];
        long csr = csr_number(disassembly);
        if (csr == 0x18) ++counts[SP_CSR_ASID_WRITE];
        else if (csr == 0x19) ++counts[SP_CSR_PGDL_WRITE];
        else if (csr == 0x1a) ++counts[SP_CSR_PGDH_WRITE];
        else if (csr == 0x0c) ++counts[SP_CSR_EENTRY_WRITE];
        else if (csr == 0x41 || csr == 0x42 || csr == 0x44)
            ++counts[SP_CSR_TIMER_WRITE];
        return;
    }
    if (starts_with(mnemonic, "iocsrwr")) ++counts[SP_IOCSR_WRITE];
    else if (starts_with(mnemonic, "invtlb")) {
        ++counts[SP_INVTLB];
        switch (first_operand_number(disassembly)) {
        case 0:
            ++counts[SP_INVTLB_OP0];
            break;
        case 4:
            ++counts[SP_INVTLB_OP4];
            break;
        case 5:
            ++counts[SP_INVTLB_OP5];
            break;
        default:
            ++counts[SP_INVTLB_OTHER];
            break;
        }
    }
    else if (!strcmp(mnemonic, "tlbfill")) ++counts[SP_TLBFILL];
    else if (!strcmp(mnemonic, "lddir")) ++counts[SP_LDDIR];
    else if (!strcmp(mnemonic, "ldpte")) ++counts[SP_LDPTE];
    else if (!strcmp(mnemonic, "idle")) ++counts[SP_IDLE];
    else if (!strcmp(mnemonic, "ertn")) ++counts[SP_ERTN];
    else if (!strcmp(mnemonic, "dbar")) ++counts[SP_DBAR];
    else if (!strcmp(mnemonic, "ibar")) ++counts[SP_IBAR];
}

static void add_inline(struct qemu_plugin_tb *tb, size_t offset, uint64_t value)
{
    if (value) {
        qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(
            tb, QEMU_PLUGIN_INLINE_ADD_U64, counter_at(offset), value);
    }
}

static void add_insn_inline(
    struct qemu_plugin_insn *insn, size_t offset, uint64_t value)
{
    qemu_plugin_register_vcpu_insn_exec_inline_per_vcpu(
        insn, QEMU_PLUGIN_INLINE_ADD_U64, counter_at(offset), value);
}

static void add_sparse_sample_callbacks(
    struct qemu_plugin_insn *insn, qemu_plugin_vcpu_udata_cb_t callback)
{
    qemu_plugin_u64 entries = counter_at(
        offsetof(struct vcpu_counters, kernel_trap_steps));
    for (unsigned int slot = 0; slot < PROLOGUE_SAMPLES; ++slot) {
        qemu_plugin_register_vcpu_insn_exec_cond_cb(
            insn, callback, QEMU_PLUGIN_CB_R_REGS,
            QEMU_PLUGIN_COND_EQ, entries,
            prologue_sample_threshold[slot],
            (void *)(uintptr_t)slot);
    }
}

/*
 * TLBRENTRY contains a PA_WIDTH-masked physical address.  Consequently QEMU
 * translates the refill vector at its low physical alias, not at the linked
 * high-half ELF address.  Treat the small refill-vector page as kernel code
 * and match both aliases so the dedicated path cannot disappear from the
 * accounting again.
 */
static gboolean is_tlb_refill_address(uint64_t address)
{
    return (address >= TLB_FILL && address < TLB_FILL_END) ||
           (address >= TLB_BREAK && address < TLB_BREAK_END) ||
           (address >= TLB_FILL_PHYS &&
            address < TLB_FILL_END_PHYS) ||
           (address >= TLB_BREAK_PHYS &&
            address < TLB_BREAK_END_PHYS);
}

static void translate_tb(qemu_plugin_id_t id, struct qemu_plugin_tb *tb)
{
    (void)id;
    uint64_t pc = qemu_plugin_tb_vaddr(tb);
    size_t count = qemu_plugin_tb_n_insns(tb);
    gboolean kernel = pc >= KBASE || is_tlb_refill_address(pc);

    if (!kernel && !count_instruction_classes) {
        add_inline(tb, offsetof(struct vcpu_counters, user_insns), count);
        /*
         * The phase marker is a getpid syscall carrying magic arguments.
         * Even the low-overhead classes=0 mode must advance the syscall
         * sequence at the actual user syscall instruction; otherwise
         * user_trap_exec sees every entry as a non-syscall and silently
         * discards both Phase1 boundaries.  Translation-time mnemonic
         * inspection adds no per-instruction runtime callback: ordinary
         * instructions still pay only the TB-level user counter, while the
         * rare syscall receives one inline scoreboard increment.
         */
        for (size_t i = 0; i < count; ++i) {
            struct qemu_plugin_insn *insn =
                qemu_plugin_tb_get_insn(tb, i);
            uint64_t address = qemu_plugin_insn_vaddr(insn);
            if (RMETA_TOUCH_PC &&
                address >= RMETA_TOUCH_PC &&
                address < RMETA_TOUCH_PC_END) {
                qemu_plugin_register_vcpu_mem_cb(
                    insn, rmeta_memory_access,
                    QEMU_PLUGIN_CB_NO_REGS,
                    QEMU_PLUGIN_MEM_R, NULL);
            }
            if (count_exact_retired) {
                qemu_plugin_register_vcpu_insn_exec_inline_per_vcpu(
                    insn, QEMU_PLUGIN_INLINE_ADD_U64,
                    counter_at(offsetof(
                        struct vcpu_counters, retired_user_insns)),
                    1);
            }
            char *disassembly = qemu_plugin_insn_disas(insn);
            char mnemonic[32];
            mnemonic_of(disassembly, mnemonic, sizeof(mnemonic));
            if (!strcmp(mnemonic, "syscall")) {
                add_insn_inline(
                    insn,
                    offsetof(
                        struct vcpu_counters, syscall_opcode_sequence),
                    1);
            }
            g_free(disassembly);
        }
        return;
    }

    /*
     * The lite profile is intentionally limited to inline TB instruction
     * budgets plus the single user-trap callback needed to recognize the
     * stdout phase markers.  It avoids per-kernel-TB scoreboards and all
     * trap/syscall/memory hot-path callbacks, which are reserved for the
     * diagnostic profiles.
     */
    if (kernel && !collect_details) {
        add_inline(tb, offsetof(struct vcpu_counters, kernel_insns), count);
        for (size_t i = 0; i < count; ++i) {
            struct qemu_plugin_insn *insn = qemu_plugin_tb_get_insn(tb, i);
            if (qemu_plugin_insn_vaddr(insn) == TU) {
                qemu_plugin_register_vcpu_insn_exec_cb(
                    insn, user_trap_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
            }
        }
        return;
    }

    struct tb_info *info = g_new0(struct tb_info, 1);
    info->pc = pc;
    info->n = count;
    info->kernel = kernel;

    for (size_t i = 0; i < count; ++i) {
        struct qemu_plugin_insn *insn = qemu_plugin_tb_get_insn(tb, i);
        uint64_t address = qemu_plugin_insn_vaddr(insn);
        if (RMETA_TOUCH_PC &&
            address >= RMETA_TOUCH_PC &&
            address < RMETA_TOUCH_PC_END) {
            qemu_plugin_register_vcpu_mem_cb(
                insn, rmeta_memory_access,
                QEMU_PLUGIN_CB_NO_REGS,
                QEMU_PLUGIN_MEM_R, NULL);
        }
        if (address >= TC && address < TC_END) {
            size_t step = (address - TC) / sizeof(uint32_t);
            add_insn_inline(
                insn,
                offsetof(struct vcpu_counters, trap_common_steps) +
                    step * sizeof(uint64_t),
                1);
        }
        if (address >= TK && address < TK_END) {
            size_t step = (address - TK) / sizeof(uint32_t);
            add_insn_inline(
                insn,
                offsetof(struct vcpu_counters, kernel_trap_steps) +
                    step * sizeof(uint64_t),
                1);
            if (step == 0) {
                add_sparse_sample_callbacks(insn, sample_prologue_entry);
            }
        }
        if (count_exact_retired) {
            qemu_plugin_register_vcpu_insn_exec_inline_per_vcpu(
                insn, QEMU_PLUGIN_INLINE_ADD_U64,
                counter_at(
                    info->kernel
                        ? offsetof(
                              struct vcpu_counters,
                              retired_kernel_insns)
                        : offsetof(
                              struct vcpu_counters,
                              retired_user_insns)),
                1);
        }
        char *disassembly = qemu_plugin_insn_disas(insn);
        char mnemonic[32];
        mnemonic_of(disassembly, mnemonic, sizeof(mnemonic));
        if (!strcmp(mnemonic, "syscall")) {
            add_insn_inline(
                insn,
                offsetof(
                    struct vcpu_counters, syscall_opcode_sequence),
                1);
        }
        ++info->classes[classify_mnemonic(mnemonic)];
        classify_special(mnemonic, disassembly, info->special);
        if (!strcmp(mnemonic, "tlbfill")) {
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, phase_refill_operation_exec,
                QEMU_PLUGIN_CB_NO_REGS,
                (void *)(uintptr_t)SP_TLBFILL);
        } else if (!strcmp(mnemonic, "lddir")) {
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, phase_refill_operation_exec,
                QEMU_PLUGIN_CB_NO_REGS,
                (void *)(uintptr_t)SP_LDDIR);
        } else if (!strcmp(mnemonic, "ldpte")) {
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, phase_refill_operation_exec,
                QEMU_PLUGIN_CB_NO_REGS,
                (void *)(uintptr_t)SP_LDPTE);
        }
        if (FA && address >= FA && address < FA_END) {
            if (address == FA) {
                ++info->special[SP_FA_ENTRY];
                qemu_plugin_register_vcpu_insn_exec_cb(
                    insn, phase_fa_entry_exec,
                    QEMU_PLUGIN_CB_NO_REGS, NULL);
            }
            if (address == FA_RETURN) {
                qemu_plugin_register_vcpu_insn_exec_cb(
                    insn, phase_fa_return_exec,
                    QEMU_PLUGIN_CB_NO_REGS, NULL);
            }
            if (starts_with(mnemonic, "invtlb")) {
                unsigned int operation;
                switch (first_operand_number(disassembly)) {
                case 0:
                    operation = SP_FA_INVTLB_OP0;
                    break;
                case 4:
                    operation = SP_FA_INVTLB_OP4;
                    break;
                case 5:
                    operation = SP_FA_INVTLB_OP5;
                    break;
                default:
                    operation = SP_FA_INVTLB_OTHER;
                    break;
                }
                ++info->special[operation];
                qemu_plugin_register_vcpu_insn_exec_cb(
                    insn, phase_fa_operation_exec,
                    QEMU_PLUGIN_CB_NO_REGS,
                    (void *)(uintptr_t)operation);
            } else if (!strcmp(mnemonic, "dbar")) {
                unsigned int operation;
                switch (first_operand_number(disassembly)) {
                case 0:
                    operation = SP_FA_DBAR0;
                    break;
                case 18:
                    operation = SP_FA_DBAR18;
                    break;
                case 20:
                    operation = SP_FA_DBAR20;
                    break;
                default:
                    operation = SP_FA_DBAR_OTHER;
                    break;
                }
                ++info->special[operation];
                qemu_plugin_register_vcpu_insn_exec_cb(
                    insn, phase_fa_operation_exec,
                    QEMU_PLUGIN_CB_NO_REGS,
                    (void *)(uintptr_t)operation);
            }
        }
        g_free(disassembly);

        if (address == TU)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, user_trap_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (address == TU_CONTEXT)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, user_context_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (address == TK_SNAPSHOT)
            add_sparse_sample_callbacks(insn, sample_prologue_csrs);
        if (address == TK_READY)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, kernel_handler_enter_exec,
                QEMU_PLUGIN_CB_NO_REGS, NULL);
        if (address == TR)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, restore_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (address == ESTAT_HOOK)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, estat_ready_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (USER_RW && address == USER_RW)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, user_rw_entry_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        if (USER_RW_ESTAT && address == USER_RW_ESTAT)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, user_rw_estat_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (USER_RW_RETURN && address == USER_RW_RETURN)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, user_rw_return_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        if (TLB_FILL &&
            (address == TLB_FILL || address == TLB_FILL_PHYS))
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, tlb_fill_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        if (TLB_BREAK &&
            (address == TLB_BREAK || address == TLB_BREAK_PHYS))
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, tlb_break_exec, QEMU_PLUGIN_CB_NO_REGS, NULL);
        if (CPY && address == CPY)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, memcpy_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (SET && address == SET)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, memset_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
        if (MOV && address == MOV)
            qemu_plugin_register_vcpu_insn_exec_cb(
                insn, memmove_exec, QEMU_PLUGIN_CB_R_REGS, NULL);
    }

    if (info->kernel) {
        add_inline(tb, offsetof(struct vcpu_counters, kernel_insns), count);
    } else {
        add_inline(tb, offsetof(struct vcpu_counters, user_insns), count);
    }
    if (count_instruction_classes) {
        for (unsigned int i = 0; i < IC_COUNT; ++i) {
            add_inline(
                tb, offsetof(struct vcpu_counters, total_classes) +
                        i * sizeof(uint64_t),
                info->classes[i]);
            if (info->kernel) {
                add_inline(
                    tb, offsetof(struct vcpu_counters, kernel_classes) +
                            i * sizeof(uint64_t),
                    info->classes[i]);
            }
        }
    }
    for (unsigned int i = 0; i < SP_COUNT; ++i) {
        add_inline(
            tb, offsetof(struct vcpu_counters, total_special) +
                    i * sizeof(uint64_t),
            info->special[i]);
        if (info->kernel) {
            add_inline(
                tb, offsetof(struct vcpu_counters, kernel_special) +
                        i * sizeof(uint64_t),
                info->special[i]);
        }
    }

    if (info->kernel) {
        info->executed = qemu_plugin_scoreboard_new(sizeof(uint64_t));
        qemu_plugin_register_vcpu_tb_exec_inline_per_vcpu(
            tb, QEMU_PLUGIN_INLINE_ADD_U64,
            qemu_plugin_scoreboard_u64(info->executed), count);
        g_mutex_lock(&aggregate_lock);
        if (__atomic_load_n(&phase_completed, __ATOMIC_ACQUIRE)) {
            info->phase_begin_insns = 0;
            info->phase_end_insns = 0;
        }
        g_ptr_array_add(kernel_tbs, info);
        g_mutex_unlock(&aggregate_lock);
    } else {
        g_free(info);
    }
}

static gint compare_tb_desc(gconstpointer left, gconstpointer right)
{
    const struct tb_info *a = left;
    const struct tb_info *b = right;
    return (b->exec_insns > a->exec_insns) -
           (b->exec_insns < a->exec_insns);
}

static void dump_memory_callers(GString *output, const char *name,
                                GHashTable *tables[MAXV])
{
    uint64_t total = 0, best = 0, best_caller = 0;
    GHashTable *merged = g_hash_table_new(NULL, NULL);
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        if (!tables[vcpu]) continue;
        GHashTableIter iterator;
        gpointer key, value;
        g_hash_table_iter_init(&iterator, tables[vcpu]);
        while (g_hash_table_iter_next(&iterator, &key, &value)) {
            uint64_t bytes = (uint64_t)(uintptr_t)value;
            uint64_t previous = (uint64_t)(uintptr_t)g_hash_table_lookup(
                merged, key);
            g_hash_table_insert(
                merged, key, (gpointer)(uintptr_t)(previous + bytes));
        }
    }
    GHashTableIter iterator;
    gpointer key, value;
    g_hash_table_iter_init(&iterator, merged);
    while (g_hash_table_iter_next(&iterator, &key, &value)) {
        uint64_t bytes = (uint64_t)(uintptr_t)value;
        total += bytes;
        if (bytes > best) {
            best = bytes;
            best_caller = (uint64_t)(uintptr_t)key;
        }
    }
    g_string_append_printf(
        output, "[%s] total=%.3fGB top_ra=%#" PRIx64
        " top=%.3fGB share=%.1f%%\n",
        name, total / 1e9, best_caller, best / 1e9,
        total ? 100.0 * best / total : 0.0);
    g_hash_table_destroy(merged);
}

static void dump_raw_taxonomy(GString *output, const char *name,
                              const uint64_t ecode[64],
                              const uint64_t is_bits[13],
                              const uint64_t is_masks[8192])
{
    g_string_append_printf(output, "\n-- %s raw ECODE --\n", name);
    for (unsigned int i = 0; i < 64; ++i) {
        if (ecode[i]) {
            g_string_append_printf(
                output, "ecode[%2u]=%12" PRIu64 "\n", i, ecode[i]);
        }
    }
    g_string_append_printf(output, "-- %s interrupt bits --\n", name);
    for (unsigned int i = 0; i < 13; ++i) {
        if (is_bits[i]) {
            g_string_append_printf(
                output, "is_bit[%2u]=%12" PRIu64 "\n", i, is_bits[i]);
        }
    }
    g_string_append_printf(output, "-- %s top interrupt masks --\n", name);
    gboolean emitted[8192] = {FALSE};
    for (unsigned int rank = 0; rank < 16; ++rank) {
        uint64_t best = 0;
        unsigned int best_mask = 0;
        for (unsigned int mask = 0; mask < 8192; ++mask) {
            if (!emitted[mask] && is_masks[mask] > best) {
                best = is_masks[mask];
                best_mask = mask;
            }
        }
        if (!best) break;
        emitted[best_mask] = TRUE;
        g_string_append_printf(
            output, "is_mask[%#05x]=%12" PRIu64 "\n", best_mask, best);
    }
}

static void plugin_exit(qemu_plugin_id_t id, void *opaque)
{
    (void)id;
    (void)opaque;
    if (__atomic_load_n(&phase_started, __ATOMIC_ACQUIRE) &&
        !__atomic_load_n(&phase_completed, __ATOMIC_ACQUIRE)) {
        __atomic_store_n(&phase_active, FALSE, __ATOMIC_RELEASE);
        snapshot_counters(phase_end_counters);
        snapshot_hot_blocks(FALSE);
    }
    g_autoptr(GString) output =
        g_string_new("\n========== [LA-PHASE1] per-vCPU ==========\n");
    uint64_t all = 0, kernel = 0, retired_all = 0, retired_kernel = 0;
    uint64_t user_traps = 0, kernel_traps = 0;
    uint64_t all_class[IC_COUNT] = {0}, kernel_class[IC_COUNT] = {0};
    uint64_t all_special[SP_COUNT] = {0}, kernel_special_sum[SP_COUNT] = {0};

    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        if (!(vcpu_seen & (1u << vcpu))) continue;
        uint64_t vcpu_user = counter_get(
            vcpu, offsetof(struct vcpu_counters, user_insns));
        uint64_t vcpu_kernel = counter_get(
            vcpu, offsetof(struct vcpu_counters, kernel_insns));
        uint64_t vcpu_total = vcpu_user + vcpu_kernel;
        uint64_t vcpu_retired_user = counter_get(
            vcpu, offsetof(struct vcpu_counters, retired_user_insns));
        uint64_t vcpu_retired_kernel = counter_get(
            vcpu, offsetof(struct vcpu_counters, retired_kernel_insns));
        uint64_t vcpu_kernel_traps = counter_get(
            vcpu, offsetof(struct vcpu_counters, kernel_trap_steps));
        if (!vcpu_total) continue;
        g_string_append_printf(
            output,
            "vcpu%2u: insn=%14" PRIu64 " kernel=%13" PRIu64
            " (%5.1f%%) trapU=%10" PRIu64 " trapK=%10" PRIu64 "\n",
            vcpu, vcpu_total, vcpu_kernel,
            vcpu_total ? 100.0 * vcpu_kernel / vcpu_total : 0,
            trap_user[vcpu], vcpu_kernel_traps);
        all += vcpu_total;
        kernel += vcpu_kernel;
        retired_all += vcpu_retired_user + vcpu_retired_kernel;
        retired_kernel += vcpu_retired_kernel;
        user_traps += trap_user[vcpu];
        kernel_traps += vcpu_kernel_traps;
        for (unsigned int i = 0; i < IC_COUNT; ++i) {
            all_class[i] += counter_get(
                vcpu, offsetof(struct vcpu_counters, total_classes) +
                          i * sizeof(uint64_t));
            kernel_class[i] += counter_get(
                vcpu, offsetof(struct vcpu_counters, kernel_classes) +
                          i * sizeof(uint64_t));
        }
        for (unsigned int i = 0; i < SP_COUNT; ++i) {
            all_special[i] += counter_get(
                vcpu, offsetof(struct vcpu_counters, total_special) +
                          i * sizeof(uint64_t));
            kernel_special_sum[i] += counter_get(
                vcpu, offsetof(struct vcpu_counters, kernel_special) +
                          i * sizeof(uint64_t));
        }
    }
    g_string_append_printf(
        output,
        "TOTAL : insn=%14" PRIu64 " kernel=%13" PRIu64
        " (%5.1f%%) trapU=%10" PRIu64 " trapK=%10" PRIu64 "\n",
        all, kernel, all ? 100.0 * kernel / all : 0, user_traps, kernel_traps);
    if (count_exact_retired) {
        g_string_append_printf(
            output,
            "RETIRED_EXACT total=%14" PRIu64 " kernel=%13" PRIu64
            " tb_budget_ratio=%8.5f\n",
            retired_all, retired_kernel,
            retired_all ? (double)all / retired_all : 0);
    }

    g_string_append(output, "\n========== [LA-PHASE1] ESTAT trap taxonomy ==========\n");
    uint64_t classified = 0;
    for (unsigned int i = 0; i < TC_COUNT; ++i) classified += trap_count[i];
    for (unsigned int i = 0; i < TC_COUNT; ++i) {
        if (!trap_count[i]) continue;
        g_string_append_printf(
            output, "%-20s count=%12" PRIu64 " share=%6.2f%%",
            trap_name[i], trap_count[i],
            classified ? 100.0 * trap_count[i] / classified : 0);
        if (trap_cost_pairs[i]) {
            g_string_append_printf(
                output, " paired=%12" PRIu64 " approx_insn=%14" PRIu64
                " avg=%9" PRIu64,
                trap_cost_pairs[i], trap_cost[i],
                trap_cost[i] / trap_cost_pairs[i]);
        }
        g_string_append_c(output, '\n');
    }
    g_string_append_printf(
        output,
        "trap-accounting: entry=%" PRIu64 " estat=%" PRIu64
        " kernel_estat=%" PRIu64 " classified=%" PRIu64
        " estat_without_entry=%" PRIu64
        " restore_without_context=%" PRIu64
        " context_overwrite=%" PRIu64
        " sync_cost_pairs=%" PRIu64
        " async_or_migrated=%" PRIu64 "\n",
        user_traps, estat_samples, kernel_estat_samples, classified,
        estat_without_user_entry,
        restore_without_pair, context_overwrites,
        sync_cost_pairs, async_or_migrated_pairs);

    g_string_append(output, "\n========== [LA-PHASE1] kernel ESTAT taxonomy ==========\n");
    uint64_t kernel_classified = 0;
    for (unsigned int i = 0; i < TC_COUNT; ++i) {
        kernel_classified += kernel_trap_count[i];
    }
    for (unsigned int i = 0; i < TC_COUNT; ++i) {
        if (!kernel_trap_count[i]) continue;
        g_string_append_printf(
            output, "%-20s count=%12" PRIu64 " share=%6.2f%%\n",
            trap_name[i], kernel_trap_count[i],
            kernel_classified
                ? 100.0 * kernel_trap_count[i] / kernel_classified
                : 0);
    }
    uint64_t kernel_handler_total = 0;
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        kernel_handler_total += kernel_handler_entry[vcpu];
    }
    g_string_append_printf(
        output,
        "kernel-trap-accounting: entry=%" PRIu64
        " handler=%" PRIu64 " estat=%" PRIu64
        " classified=%" PRIu64 "\n",
        kernel_traps, kernel_handler_total,
        kernel_estat_samples, kernel_classified);

    g_string_append(
        output,
        "\n========== [LA-PHASE1] trap prologue exact steps ==========\n");
    for (unsigned int step = 0; step < trap_common_steps; ++step) {
        uint64_t total = 0;
        g_string_append_printf(
            output, "trap-common step=%2u pc=0x%" PRIx64,
            step, TC + step * sizeof(uint32_t));
        for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
            if (!(vcpu_seen & (1u << vcpu))) continue;
            uint64_t value = counter_get(
                vcpu,
                offsetof(struct vcpu_counters, trap_common_steps) +
                    step * sizeof(uint64_t));
            total += value;
            if (value) {
                g_string_append_printf(
                    output, " vcpu%u=%" PRIu64, vcpu, value);
            }
        }
        g_string_append_printf(output, " total=%" PRIu64 "\n", total);
    }
    for (unsigned int step = 0; step < kernel_trap_steps; ++step) {
        uint64_t total = 0;
        g_string_append_printf(
            output, "kernel-prologue step=%2u pc=0x%" PRIx64,
            step, TK + step * sizeof(uint32_t));
        for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
            if (!(vcpu_seen & (1u << vcpu))) continue;
            uint64_t value = counter_get(
                vcpu,
                offsetof(struct vcpu_counters, kernel_trap_steps) +
                    step * sizeof(uint64_t));
            total += value;
            if (value) {
                g_string_append_printf(
                    output, " vcpu%u=%" PRIu64, vcpu, value);
            }
        }
        g_string_append_printf(output, " total=%" PRIu64 "\n", total);
    }
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        for (unsigned int slot = 0; slot < PROLOGUE_SAMPLES; ++slot) {
            struct prologue_sample *sample =
                &prologue_samples[vcpu][slot];
            if (!sample->entry_valid && !sample->csrs_valid) continue;
            g_string_append_printf(
                output,
                "prologue-sample vcpu=%u threshold=%" PRIu64
                " entry=%u csrs=%u sp=0x%" PRIx64
                " badv=0x%" PRIx64 " ra=0x%" PRIx64
                " fp=0x%" PRIx64 " prmd=0x%" PRIx64
                " era=0x%" PRIx64 "\n",
                vcpu, prologue_sample_threshold[slot],
                sample->entry_valid, sample->csrs_valid,
                sample->sp, sample->badv, sample->ra, sample->fp,
                sample->prmd, sample->era);
        }
    }

    dump_raw_taxonomy(
        output, "ordinary-user", raw_ecode, raw_is_bits, raw_is_masks);
    dump_raw_taxonomy(
        output, "ordinary-kernel", kernel_raw_ecode,
        kernel_raw_is_bits, kernel_raw_is_masks);

    uint64_t urw_entry_total = 0, urw_classified_total = 0;
    uint64_t urw_return_total = 0, refill_total = 0, refill_break_total = 0;
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        urw_entry_total += user_rw_entry[vcpu];
        urw_classified_total += user_rw_classified[vcpu];
        urw_return_total += user_rw_return[vcpu];
        refill_total += tlb_refill[vcpu];
        refill_break_total += tlb_refill_break[vcpu];
    }
    g_assert(refill_break_total <= refill_total);
    g_string_append(
        output, "\n========== [LA-PHASE1] dedicated exception paths ==========\n");
    g_string_append_printf(
        output,
        "user-rw-probe entry=%" PRIu64 " classified=%" PRIu64
        " return=%" PRIu64 "\n",
        urw_entry_total, urw_classified_total, urw_return_total);
    for (unsigned int ecode = 0; ecode < 64; ++ecode) {
        if (user_rw_class[ecode]) {
            g_string_append_printf(
                output, "user-rw ecode[%2u]=%12" PRIu64 "\n",
                ecode, user_rw_class[ecode]);
        }
    }
    g_string_append_printf(
        output,
        "tlb-refill total=%" PRIu64 " success=%" PRIu64
        " break=%" PRIu64 "\n",
        refill_total, refill_total - refill_break_total, refill_break_total);
    g_string_append_printf(
        output,
        "tlb-refill-address va=0x%" PRIx64 " pa=0x%" PRIx64
        " break_va=0x%" PRIx64 " break_pa=0x%" PRIx64 "\n",
        TLB_FILL, TLB_FILL_PHYS, TLB_BREAK, TLB_BREAK_PHYS);
    g_string_append_printf(
        output,
        "phase-markers syscalls=%" PRIu64 " estat=%" PRIu64
        " restore=%" PRIu64 "\n",
        marker_syscalls, marker_estat, marker_restore);
    uint64_t rmeta_active = 0, rmeta_touching = 0;
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        rmeta_active += rmeta_context[vcpu].active != 0;
        rmeta_touching += rmeta_context[vcpu].touching != 0;
    }
    g_string_append_printf(
        output,
        "rmeta-protocol map=%" PRIu64 " touch_begin=%" PRIu64
        " touch_end=%" PRIu64 " unmap=%" PRIu64
        " worker_done=%" PRIu64 " mem=%" PRIu64
        " pages=%u no_hwaddr=%" PRIu64 " io_hwaddr=%" PRIu64
        " rustc_begin=%" PRIu64 " rustc_end=%" PRIu64
        " rustc_active=%" PRIu64 " overlap_pages=%" PRIu64
        " post_phase=%" PRIu64
        " errors=%" PRIu64 " active=%" PRIu64
        " touching=%" PRIu64 "\n",
        rmeta_map_begin, rmeta_touch_begin, rmeta_touch_end,
        rmeta_unmap_done, rmeta_worker_done, rmeta_mem_accesses,
        rmeta_page_records ? rmeta_page_records->len : 0,
        rmeta_no_hwaddr, rmeta_io_hwaddr,
        rmeta_rustc_begin, rmeta_rustc_end,
        __atomic_load_n(&rmeta_rustc_active, __ATOMIC_ACQUIRE),
        rmeta_overlap_pages, rmeta_post_phase_accesses,
        rmeta_protocol_errors,
        rmeta_active, rmeta_touching);
    if (rmeta_page_records) {
        for (guint index = 0; index < rmeta_page_records->len; ++index) {
            const struct rmeta_page_record *record =
                g_ptr_array_index(rmeta_page_records, index);
            g_string_append_printf(
                output,
                "rmeta-page token=%" PRIu64 " file=%" PRIu64
                " page=%" PRIu64 " vcpu=%u va=0x%" PRIx64
                " pa=0x%" PRIx64 " accesses=%" PRIu64 "\n",
                record->key.token, record->key.file_id,
                record->key.page, record->first_vcpu,
                record->va_page, record->pa_page, record->accesses);
        }
    }
    g_string_append_printf(
        output,
        "phase-write-boundary enabled=%d calls=%" PRIu64
        " bytes=%" PRIu64 " ignored=%" PRIu64
        " lookalikes=%" PRIu64
        " read_failures=%" PRIu64 " begin=%" PRIu64
        " end=%" PRIu64 " success=%" PRIu64
        " failure=%" PRIu64 " begin_vcpu=%u begin_len=%" PRIu64
        " end_vcpu=%u end_len=%" PRIu64 "\n",
        phase_from_write ? 1 : 0, phase_write_calls, phase_write_bytes,
        phase_write_ignored, phase_write_lookalikes,
        phase_write_read_failures,
        phase_write_begin_hits, phase_write_end_hits,
        phase_write_end_success_hits, phase_write_end_failure_hits,
        __atomic_load_n(&phase_write_begin_vcpu, __ATOMIC_RELAXED),
        __atomic_load_n(&phase_write_begin_length, __ATOMIC_RELAXED),
        __atomic_load_n(&phase_write_end_vcpu, __ATOMIC_RELAXED),
        __atomic_load_n(&phase_write_end_length, __ATOMIC_RELAXED));

    g_string_append(output, "\n========== [LA-PHASE1] syscall histogram ==========\n");
    int syscall_index[NSYS], syscall_used = 0;
    for (int i = 0; i < NSYS; ++i)
        if (syscall_count[i]) syscall_index[syscall_used++] = i;
    for (int i = 0; i < syscall_used; ++i)
        for (int j = i + 1; j < syscall_used; ++j)
            if (syscall_count[syscall_index[j]] > syscall_count[syscall_index[i]]) {
                int temporary = syscall_index[i];
                syscall_index[i] = syscall_index[j];
                syscall_index[j] = temporary;
            }
    for (int i = 0; i < syscall_used && i < 40; ++i) {
        int number = syscall_index[i];
        g_string_append_printf(
            output, "nr=%3d count=%12" PRIu64,
            number, syscall_count[number]);
        if (syscall_cost_pairs[number]) {
            g_string_append_printf(
                output, " paired=%12" PRIu64 " approx_insn=%14" PRIu64
                " avg=%9" PRIu64,
                syscall_cost_pairs[number], syscall_cost[number],
                syscall_cost[number] / syscall_cost_pairs[number]);
        }
        g_string_append_c(output, '\n');
    }
    if (unknown_syscalls)
        g_string_append_printf(output, "nr>=512 count=%" PRIu64 "\n", unknown_syscalls);
    g_string_append_printf(
        output, "syscall-without-opcode=%" PRIu64 "\n",
        syscall_without_opcode);

    g_string_append(output, "\n========== [LA-PHASE1] instruction classes ==========\n");
    if (!count_instruction_classes) {
        g_string_append(
            output,
            "disabled in low-overhead full-run mode; use the calibrated "
            "detailed sample for broad class ratios\n");
    } else {
        for (unsigned int i = 0; i < IC_COUNT; ++i) {
            g_string_append_printf(
                output,
                "%-18s guest=%14" PRIu64 " (%6.2f%%)"
                " kernel=%14" PRIu64 " (%6.2f%%)\n",
                insn_class_name[i], all_class[i],
                all ? 100.0 * all_class[i] / all : 0,
                kernel_class[i], kernel ? 100.0 * kernel_class[i] / kernel : 0);
        }
    }

    g_string_append(output, "\n========== [LA-PHASE1] privileged operations ==========\n");
    uint64_t all_invtlb_classified =
        all_special[SP_INVTLB_OP0] +
        all_special[SP_INVTLB_OP4] +
        all_special[SP_INVTLB_OP5] +
        all_special[SP_INVTLB_OTHER];
    uint64_t kernel_invtlb_classified =
        kernel_special_sum[SP_INVTLB_OP0] +
        kernel_special_sum[SP_INVTLB_OP4] +
        kernel_special_sum[SP_INVTLB_OP5] +
        kernel_special_sum[SP_INVTLB_OTHER];
    g_assert(all_special[SP_INVTLB] == all_invtlb_classified);
    g_assert(kernel_special_sum[SP_INVTLB] == kernel_invtlb_classified);
    g_string_append_printf(
        output,
        "invtlb-accounting observed=%" PRIu64
        " observed_classified=%" PRIu64
        " kernel=%" PRIu64 " kernel_classified=%" PRIu64 "\n",
        all_special[SP_INVTLB], all_invtlb_classified,
        kernel_special_sum[SP_INVTLB], kernel_invtlb_classified);
    uint64_t global_fa_inflight = 0, phase_fa_inflight = 0;
    uint64_t refill_inflight = 0, phase_refill_inflight = 0;
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        if (fault_around_pending[vcpu].active) {
            ++global_fa_inflight;
            if (fault_around_pending[vcpu].phase) {
                ++phase_fa_inflight;
            }
        }
        if (tlb_refill_pending[vcpu].active) {
            ++refill_inflight;
            if (tlb_refill_pending[vcpu].phase) {
                ++phase_refill_inflight;
            }
        }
    }
    g_string_append_printf(
        output,
        "global-fault-around entry=%" PRIu64
        " invtlb_op0=%" PRIu64 " invtlb_op4=%" PRIu64
        " invtlb_op5=%" PRIu64 " invtlb_other=%" PRIu64
        " dbar0=%" PRIu64 " dbar18=%" PRIu64
        " dbar20=%" PRIu64 " dbar_other=%" PRIu64
        " inflight=%" PRIu64 " overwrites=%" PRIu64 "\n",
        global_fa_exact[SP_FA_ENTRY],
        global_fa_exact[SP_FA_INVTLB_OP0],
        global_fa_exact[SP_FA_INVTLB_OP4],
        global_fa_exact[SP_FA_INVTLB_OP5],
        global_fa_exact[SP_FA_INVTLB_OTHER],
        global_fa_exact[SP_FA_DBAR0],
        global_fa_exact[SP_FA_DBAR18],
        global_fa_exact[SP_FA_DBAR20],
        global_fa_exact[SP_FA_DBAR_OTHER],
        global_fa_inflight, fault_around_overwrites);
    for (unsigned int i = 0; i < SP_COUNT; ++i) {
        g_string_append_printf(
            output, "%-18s observed=%12" PRIu64 " kernel=%12" PRIu64 "\n",
            special_name[i], all_special[i], kernel_special_sum[i]);
    }
    if (!count_instruction_classes) {
        g_string_append(
            output,
            "note: low-overhead mode scans kernel TBs only; observed equals "
            "kernel for special operations\n");
    }

    g_string_append(
        output, "\n========== [LA-PHASE1-WINDOW] exact boundary summary ==========\n");
    g_string_append_printf(
        output, "started=%d completed=%d metric=tb_instruction_budget\n",
        __atomic_load_n(&phase_started, __ATOMIC_ACQUIRE) ? 1 : 0,
        __atomic_load_n(&phase_completed, __ATOMIC_ACQUIRE) ? 1 : 0);
    uint64_t phase_all = 0, phase_kernel = 0;
    uint64_t phase_retired_all = 0, phase_retired_kernel = 0;
    uint64_t phase_user_traps_total = 0, phase_kernel_traps_total = 0;
    uint64_t phase_kernel_handler_total = 0;
    uint64_t phase_special[SP_COUNT] = {0};
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        uint64_t user_delta =
            phase_end_counters[vcpu].user_insns -
            phase_begin_counters[vcpu].user_insns;
        uint64_t kernel_delta =
            phase_end_counters[vcpu].kernel_insns -
            phase_begin_counters[vcpu].kernel_insns;
        uint64_t total_delta = user_delta + kernel_delta;
        uint64_t retired_user_delta =
            phase_end_counters[vcpu].retired_user_insns -
            phase_begin_counters[vcpu].retired_user_insns;
        uint64_t retired_kernel_delta =
            phase_end_counters[vcpu].retired_kernel_insns -
            phase_begin_counters[vcpu].retired_kernel_insns;
        uint64_t kernel_trap_delta =
            phase_end_counters[vcpu].kernel_trap_steps[0] -
            phase_begin_counters[vcpu].kernel_trap_steps[0];
        if (total_delta) {
            g_string_append_printf(
                output,
                "vcpu%2u: budget=%14" PRIu64 " kernel=%13" PRIu64
                " (%5.1f%%) trapU=%10" PRIu64 " trapK=%10" PRIu64 "\n",
                vcpu, total_delta, kernel_delta,
                total_delta ? 100.0 * kernel_delta / total_delta : 0,
                phase_trap_user[vcpu], kernel_trap_delta);
        }
        phase_all += total_delta;
        phase_kernel += kernel_delta;
        phase_retired_all += retired_user_delta + retired_kernel_delta;
        phase_retired_kernel += retired_kernel_delta;
        phase_user_traps_total += phase_trap_user[vcpu];
        phase_kernel_traps_total += kernel_trap_delta;
        phase_kernel_handler_total += phase_kernel_handler_entry[vcpu];
        for (unsigned int i = 0; i < SP_COUNT; ++i) {
            phase_special[i] +=
                phase_end_counters[vcpu].kernel_special[i] -
                phase_begin_counters[vcpu].kernel_special[i];
        }
    }
    g_string_append_printf(
        output,
        "PHASE1_TOTAL budget=%14" PRIu64 " kernel=%13" PRIu64
        " (%5.1f%%) trapU=%10" PRIu64 " trapK=%10" PRIu64 "\n",
        phase_all, phase_kernel,
        phase_all ? 100.0 * phase_kernel / phase_all : 0,
        phase_user_traps_total, phase_kernel_traps_total);
    if (count_exact_retired) {
        g_string_append_printf(
            output,
            "PHASE1_RETIRED_EXACT total=%14" PRIu64
            " kernel=%13" PRIu64 " tb_budget_ratio=%8.5f\n",
            phase_retired_all, phase_retired_kernel,
            phase_retired_all
                ? (double)phase_all / phase_retired_all
                : 0);
    }

    uint64_t phase_classified = 0, phase_kernel_classified = 0;
    for (unsigned int i = 0; i < TC_COUNT; ++i) {
        phase_classified += phase_trap_count[i];
        phase_kernel_classified += phase_kernel_trap_count[i];
    }
    g_string_append(output, "-- phase1 ordinary user taxonomy --\n");
    for (unsigned int i = 0; i < TC_COUNT; ++i) {
        if (!phase_trap_count[i]) continue;
        g_string_append_printf(
            output, "%-20s count=%12" PRIu64 " share=%6.2f%%",
            trap_name[i], phase_trap_count[i],
            phase_classified
                ? 100.0 * phase_trap_count[i] / phase_classified
                : 0);
        if (phase_trap_cost_pairs[i]) {
            g_string_append_printf(
                output,
                " sync_pairs=%12" PRIu64 " span_budget=%14" PRIu64
                " avg=%9" PRIu64,
                phase_trap_cost_pairs[i], phase_trap_cost[i],
                phase_trap_cost[i] / phase_trap_cost_pairs[i]);
        }
        g_string_append_c(output, '\n');
    }
    g_string_append_printf(
        output,
        "phase-user-accounting entry=%" PRIu64
        " classified=%" PRIu64 " boundary_skew=%" PRIu64 "\n",
        phase_user_traps_total, phase_classified,
        phase_user_traps_total >= phase_classified
            ? phase_user_traps_total - phase_classified
            : phase_classified - phase_user_traps_total);
    g_string_append(output, "-- phase1 ordinary kernel taxonomy --\n");
    for (unsigned int i = 0; i < TC_COUNT; ++i) {
        if (!phase_kernel_trap_count[i]) continue;
        g_string_append_printf(
            output, "%-20s count=%12" PRIu64 " share=%6.2f%%\n",
            trap_name[i], phase_kernel_trap_count[i],
            phase_kernel_classified
                ? 100.0 * phase_kernel_trap_count[i] /
                      phase_kernel_classified
                : 0);
    }
    g_string_append_printf(
        output,
        "phase-kernel-accounting entry=%" PRIu64
        " handler=%" PRIu64 " classified=%" PRIu64 "\n",
        phase_kernel_traps_total, phase_kernel_handler_total,
        phase_kernel_classified);
    dump_raw_taxonomy(
        output, "phase1-ordinary-user", phase_raw_ecode,
        phase_raw_is_bits, phase_raw_is_masks);
    dump_raw_taxonomy(
        output, "phase1-ordinary-kernel", phase_kernel_raw_ecode,
        phase_kernel_raw_is_bits, phase_kernel_raw_is_masks);

    uint64_t phase_urw_entry = 0, phase_urw_classified = 0;
    uint64_t phase_urw_return = 0, phase_refill = 0, phase_refill_break = 0;
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        phase_urw_entry += phase_user_rw_entry[vcpu];
        phase_urw_classified += phase_user_rw_classified[vcpu];
        phase_urw_return += phase_user_rw_return[vcpu];
        phase_refill += phase_tlb_refill[vcpu];
        phase_refill_break += phase_tlb_refill_break[vcpu];
    }
    g_assert(phase_refill_break <= phase_refill);
    g_string_append_printf(
        output,
        "phase-user-rw entry=%" PRIu64 " classified=%" PRIu64
        " return=%" PRIu64 "\n",
        phase_urw_entry, phase_urw_classified, phase_urw_return);
    for (unsigned int ecode = 0; ecode < 64; ++ecode) {
        if (phase_user_rw_class[ecode]) {
            g_string_append_printf(
                output, "phase-user-rw ecode[%2u]=%12" PRIu64 "\n",
                ecode, phase_user_rw_class[ecode]);
        }
    }
    g_string_append_printf(
        output,
        "phase-tlb-refill total=%" PRIu64 " success=%" PRIu64
        " break=%" PRIu64 "\n",
        phase_refill, phase_refill - phase_refill_break,
        phase_refill_break);
    g_string_append_printf(
        output,
        "phase-tlb-lifecycle inflight=%" PRIu64
        " phase_inflight=%" PRIu64 " overwrites=%" PRIu64 "\n",
        refill_inflight, phase_refill_inflight,
        tlb_refill_overwrites);
    g_string_append_printf(
        output,
        "phase-tlb-ops tlbfill=%" PRIu64
        " lddir=%" PRIu64 " ldpte=%" PRIu64 "\n",
        __atomic_load_n(&phase_refill_tlbfill, __ATOMIC_RELAXED),
        __atomic_load_n(&phase_refill_lddir, __ATOMIC_RELAXED),
        __atomic_load_n(&phase_refill_ldpte, __ATOMIC_RELAXED));
    uint64_t phase_invtlb_classified =
        phase_special[SP_INVTLB_OP0] +
        phase_special[SP_INVTLB_OP4] +
        phase_special[SP_INVTLB_OP5] +
        phase_special[SP_INVTLB_OTHER];
    uint64_t phase_invtlb_skew =
        phase_special[SP_INVTLB] >= phase_invtlb_classified
            ? phase_special[SP_INVTLB] - phase_invtlb_classified
            : phase_invtlb_classified - phase_special[SP_INVTLB];
    g_string_append_printf(
        output,
        "phase-invtlb-accounting total=%" PRIu64
        " classified=%" PRIu64 " boundary_skew=%" PRIu64 "\n",
        phase_special[SP_INVTLB], phase_invtlb_classified,
        phase_invtlb_skew);
    g_string_append_printf(
        output,
        "phase-fault-around-snapshot entry=%" PRIu64
        " invtlb_op0=%" PRIu64 " invtlb_op4=%" PRIu64
        " invtlb_op5=%" PRIu64 " invtlb_other=%" PRIu64
        " dbar0=%" PRIu64 " dbar18=%" PRIu64
        " dbar20=%" PRIu64 " dbar_other=%" PRIu64 "\n",
        phase_special[SP_FA_ENTRY],
        phase_special[SP_FA_INVTLB_OP0],
        phase_special[SP_FA_INVTLB_OP4],
        phase_special[SP_FA_INVTLB_OP5],
        phase_special[SP_FA_INVTLB_OTHER],
        phase_special[SP_FA_DBAR0],
        phase_special[SP_FA_DBAR18],
        phase_special[SP_FA_DBAR20],
        phase_special[SP_FA_DBAR_OTHER]);
    g_string_append_printf(
        output,
        "phase-fault-around entry=%" PRIu64
        " invtlb_op0=%" PRIu64 " invtlb_op4=%" PRIu64
        " invtlb_op5=%" PRIu64 " invtlb_other=%" PRIu64
        " dbar0=%" PRIu64 " dbar18=%" PRIu64
        " dbar20=%" PRIu64 " dbar_other=%" PRIu64
        " inflight=%" PRIu64 " overwrites=%" PRIu64 "\n",
        __atomic_load_n(
            &phase_fa_exact[SP_FA_ENTRY], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_INVTLB_OP0], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_INVTLB_OP4], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_INVTLB_OP5], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_INVTLB_OTHER], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_DBAR0], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_DBAR18], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_DBAR20], __ATOMIC_RELAXED),
        __atomic_load_n(
            &phase_fa_exact[SP_FA_DBAR_OTHER], __ATOMIC_RELAXED),
        phase_fa_inflight, fault_around_overwrites);
    g_string_append(output, "-- phase1 privileged operations --\n");
    for (unsigned int i = 0; i < SP_COUNT; ++i) {
        if (phase_special[i] ||
            (i >= SP_INVTLB_OP0 && i <= SP_INVTLB_OTHER) ||
            (i >= SP_FA_ENTRY && i <= SP_FA_DBAR_OTHER)) {
            g_string_append_printf(
                output, "%-18s kernel=%12" PRIu64 "\n",
                special_name[i], phase_special[i]);
        }
    }
    g_string_append(output, "-- phase1 syscall histogram --\n");
    int phase_syscall_index[NSYS], phase_syscall_used = 0;
    for (int i = 0; i < NSYS; ++i) {
        if (phase_syscall_count[i]) {
            phase_syscall_index[phase_syscall_used++] = i;
        }
    }
    for (int i = 0; i < phase_syscall_used; ++i) {
        for (int j = i + 1; j < phase_syscall_used; ++j) {
            if (phase_syscall_count[phase_syscall_index[j]] >
                phase_syscall_count[phase_syscall_index[i]]) {
                int temporary = phase_syscall_index[i];
                phase_syscall_index[i] = phase_syscall_index[j];
                phase_syscall_index[j] = temporary;
            }
        }
    }
    for (int i = 0; i < phase_syscall_used && i < 64; ++i) {
        int number = phase_syscall_index[i];
        g_string_append_printf(
            output, "nr=%3d count=%12" PRIu64,
            number, phase_syscall_count[number]);
        if (phase_syscall_cost_pairs[number]) {
            g_string_append_printf(
                output,
                " sync_pairs=%12" PRIu64 " span_budget=%14" PRIu64
                " avg=%9" PRIu64,
                phase_syscall_cost_pairs[number],
                phase_syscall_cost[number],
                phase_syscall_cost[number] /
                    phase_syscall_cost_pairs[number]);
        }
        g_string_append_c(output, '\n');
    }

    g_string_append(output, "\n========== [LA-PHASE1] top kernel basic blocks ==========\n");
    GHashTable *by_pc = g_hash_table_new(NULL, NULL);
    for (guint i = 0; i < kernel_tbs->len; ++i) {
        struct tb_info *tb = g_ptr_array_index(kernel_tbs, i);
        uint64_t executed = qemu_plugin_u64_sum(
            qemu_plugin_scoreboard_u64(tb->executed));
        if (!executed) continue;
        uint64_t previous = (uint64_t)(uintptr_t)g_hash_table_lookup(
            by_pc, (gpointer)(uintptr_t)tb->pc);
        g_hash_table_insert(
            by_pc, (gpointer)(uintptr_t)tb->pc,
            (gpointer)(uintptr_t)(previous + executed));
    }
    GArray *hot = g_array_new(FALSE, FALSE, sizeof(struct tb_info));
    GHashTableIter iterator;
    gpointer key, value;
    g_hash_table_iter_init(&iterator, by_pc);
    while (g_hash_table_iter_next(&iterator, &key, &value)) {
        struct tb_info item = {
            .pc = (uint64_t)(uintptr_t)key,
            .exec_insns = (uint64_t)(uintptr_t)value,
            .kernel = 1,
        };
        g_array_append_val(hot, item);
    }
    g_array_sort(hot, compare_tb_desc);
    for (guint i = 0; i < hot->len && i < 100; ++i) {
        struct tb_info *item = &g_array_index(hot, struct tb_info, i);
        g_string_append_printf(
            output, "%3u pc=%#018" PRIx64 " insn=%14" PRIu64
            " share=%6.2f%%\n",
            i + 1, item->pc, item->exec_insns,
            kernel ? 100.0 * item->exec_insns / kernel : 0);
    }
    g_array_free(hot, TRUE);
    g_hash_table_destroy(by_pc);

    g_string_append(
        output,
        "\n========== [LA-PHASE1-WINDOW] top kernel basic blocks ==========\n");
    GHashTable *phase_by_pc = g_hash_table_new(NULL, NULL);
    for (guint i = 0; i < kernel_tbs->len; ++i) {
        struct tb_info *tb = g_ptr_array_index(kernel_tbs, i);
        uint64_t executed =
            tb->phase_end_insns >= tb->phase_begin_insns
                ? tb->phase_end_insns - tb->phase_begin_insns
                : 0;
        if (!executed) continue;
        uint64_t previous = (uint64_t)(uintptr_t)g_hash_table_lookup(
            phase_by_pc, (gpointer)(uintptr_t)tb->pc);
        g_hash_table_insert(
            phase_by_pc, (gpointer)(uintptr_t)tb->pc,
            (gpointer)(uintptr_t)(previous + executed));
    }
    GArray *phase_hot = g_array_new(FALSE, FALSE, sizeof(struct tb_info));
    g_hash_table_iter_init(&iterator, phase_by_pc);
    while (g_hash_table_iter_next(&iterator, &key, &value)) {
        struct tb_info item = {
            .pc = (uint64_t)(uintptr_t)key,
            .exec_insns = (uint64_t)(uintptr_t)value,
            .kernel = 1,
        };
        g_array_append_val(phase_hot, item);
    }
    g_array_sort(phase_hot, compare_tb_desc);
    uint64_t emitted_phase_hot = 0;
    guint phase_hot_limit = MIN(phase_hot->len, 5000u);
    for (guint i = 0; i < phase_hot_limit; ++i) {
        struct tb_info *item = &g_array_index(
            phase_hot, struct tb_info, i);
        emitted_phase_hot += item->exec_insns;
        g_string_append_printf(
            output, "%4u pc=%#018" PRIx64 " budget=%14" PRIu64
            " share=%6.2f%%\n",
            i + 1, item->pc, item->exec_insns,
            phase_kernel ? 100.0 * item->exec_insns / phase_kernel : 0);
    }
    g_string_append_printf(
        output,
        "phase-hot-coverage entries=%u/%u budget=%" PRIu64
        " coverage=%6.2f%%\n",
        phase_hot_limit, phase_hot->len, emitted_phase_hot,
        phase_kernel ? 100.0 * emitted_phase_hot / phase_kernel : 0);
    g_array_free(phase_hot, TRUE);
    g_hash_table_destroy(phase_by_pc);

    g_string_append(
        output, "\n========== [LA-PHASE1-WINDOW] memory primitives ==========\n");
    dump_memory_callers(output, "MEMCPY", memcpy_callers);
    dump_memory_callers(output, "MEMSET", memset_callers);
    dump_memory_callers(output, "MEMMOVE", memmove_callers);
    g_string_append(output, "========== [LA-PHASE1] END ==========\n");
    qemu_plugin_outs(output->str);

    for (guint i = 0; i < kernel_tbs->len; ++i) {
        struct tb_info *tb = g_ptr_array_index(kernel_tbs, i);
        qemu_plugin_scoreboard_free(tb->executed);
        g_free(tb);
    }
    g_ptr_array_free(kernel_tbs, TRUE);
    for (unsigned int vcpu = 0; vcpu < MAXV; ++vcpu) {
        if (register_scratch[vcpu]) {
            g_byte_array_free(register_scratch[vcpu], TRUE);
        }
        if (phase_write_scratch[vcpu]) {
            g_byte_array_free(phase_write_scratch[vcpu], TRUE);
        }
        if (memcpy_callers[vcpu]) g_hash_table_destroy(memcpy_callers[vcpu]);
        if (memset_callers[vcpu]) g_hash_table_destroy(memset_callers[vcpu]);
        if (memmove_callers[vcpu]) g_hash_table_destroy(memmove_callers[vcpu]);
    }
    g_hash_table_destroy(trap_records);
    if (rmeta_page_records) {
        for (guint index = 0; index < rmeta_page_records->len; ++index) {
            g_free(g_ptr_array_index(rmeta_page_records, index));
        }
        g_ptr_array_free(rmeta_page_records, TRUE);
    }
    if (rmeta_pages) {
        g_hash_table_destroy(rmeta_pages);
    }
    qemu_plugin_scoreboard_free(counters);
}

static gboolean instruction_span(uint64_t start, uint64_t end,
                                 unsigned int capacity,
                                 unsigned int *steps)
{
    if (!start || end <= start || ((end - start) % sizeof(uint32_t)) != 0)
        return FALSE;
    uint64_t count = (end - start) / sizeof(uint32_t);
    if (!count || count > capacity)
        return FALSE;
    *steps = count;
    return TRUE;
}

QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id,
                                           const qemu_info_t *info,
                                           int argc, char **argv)
{
    (void)info;
    for (int i = 0; i < argc; ++i) {
        if (!strncmp(argv[i], "tc=", 3))
            TC = g_ascii_strtoull(argv[i] + 3, NULL, 0);
        else if (!strncmp(argv[i], "tce=", 4))
            TC_END = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "tu=", 3))
            TU = g_ascii_strtoull(argv[i] + 3, NULL, 0);
        else if (!strncmp(argv[i], "tuc=", 4))
            TU_CONTEXT = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "tk=", 3))
            TK = g_ascii_strtoull(argv[i] + 3, NULL, 0);
        else if (!strncmp(argv[i], "tke=", 4))
            TK_END = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "tks=", 4))
            TK_SNAPSHOT = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "tkr=", 4))
            TK_READY = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "tr=", 3))
            TR = g_ascii_strtoull(argv[i] + 3, NULL, 0);
        else if (!strncmp(argv[i], "estat=", 6))
            ESTAT_HOOK = g_ascii_strtoull(argv[i] + 6, NULL, 0);
        else if (!strncmp(argv[i], "estatreg=", 9))
            ESTAT_REG = g_ascii_strtoull(argv[i] + 9, NULL, 0);
        else if (!strncmp(argv[i], "kbase=", 6))
            KBASE = g_ascii_strtoull(argv[i] + 6, NULL, 0);
        else if (!strncmp(argv[i], "fa=", 3))
            FA = g_ascii_strtoull(argv[i] + 3, NULL, 0);
        else if (!strncmp(argv[i], "faend=", 6))
            FA_END = g_ascii_strtoull(argv[i] + 6, NULL, 0);
        else if (!strncmp(argv[i], "faret=", 6))
            FA_RETURN = g_ascii_strtoull(argv[i] + 6, NULL, 0);
        else if (!strncmp(argv[i], "cpy=", 4))
            CPY = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "set=", 4))
            SET = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "mov=", 4))
            MOV = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "classes=", 8))
            count_instruction_classes =
                g_ascii_strtoull(argv[i] + 8, NULL, 0) != 0;
        else if (!strncmp(argv[i], "retired=", 8))
            count_exact_retired =
                g_ascii_strtoull(argv[i] + 8, NULL, 0) != 0;
        else if (!strncmp(argv[i], "details=", 8))
            collect_details =
                g_ascii_strtoull(argv[i] + 8, NULL, 0) != 0;
        else if (!strncmp(argv[i], "autowrite=", 10))
            phase_from_write =
                g_ascii_strtoull(argv[i] + 10, NULL, 0) != 0;
        else if (!strncmp(argv[i], "urw=", 4))
            USER_RW = g_ascii_strtoull(argv[i] + 4, NULL, 0);
        else if (!strncmp(argv[i], "urwe=", 5))
            USER_RW_ESTAT = g_ascii_strtoull(argv[i] + 5, NULL, 0);
        else if (!strncmp(argv[i], "urwr=", 5))
            USER_RW_RETURN = g_ascii_strtoull(argv[i] + 5, NULL, 0);
        else if (!strncmp(argv[i], "tlbfill=", 8))
            TLB_FILL = g_ascii_strtoull(argv[i] + 8, NULL, 0);
        else if (!strncmp(argv[i], "tlbfillend=", 11))
            TLB_FILL_END = g_ascii_strtoull(argv[i] + 11, NULL, 0);
        else if (!strncmp(argv[i], "tlbbreak=", 9))
            TLB_BREAK = g_ascii_strtoull(argv[i] + 9, NULL, 0);
        else if (!strncmp(argv[i], "tlbbreakend=", 12))
            TLB_BREAK_END = g_ascii_strtoull(argv[i] + 12, NULL, 0);
        else if (!strncmp(argv[i], "pamask=", 7))
            PA_MASK = g_ascii_strtoull(argv[i] + 7, NULL, 0);
        else if (!strncmp(argv[i], "rtouch=", 7))
            RMETA_TOUCH_PC = g_ascii_strtoull(argv[i] + 7, NULL, 0);
        else if (!strncmp(argv[i], "rtouchend=", 10))
            RMETA_TOUCH_PC_END =
                g_ascii_strtoull(argv[i] + 10, NULL, 0);
    }
    if (!TC || !TC_END || !TU || !TU_CONTEXT ||
        !TK || !TK_END || !TK_SNAPSHOT || !TK_READY ||
        !TR || !ESTAT_HOOK || ESTAT_REG >= G_N_ELEMENTS(regs) ||
        !USER_RW || !USER_RW_ESTAT || !USER_RW_RETURN ||
        !TLB_FILL || !TLB_FILL_END ||
        !TLB_BREAK || !TLB_BREAK_END ||
        !PA_MASK || !KBASE ||
        ((FA == 0) != (FA_END == 0)) ||
        ((FA == 0) != (FA_RETURN == 0))) {
        fprintf(
            stderr,
            "la_phase1: symbol-derived tc/tce/tu/tuc/tk/tke/tks/tkr/"
            "tr/estat/estatreg/urw/urwe/urwr/tlbfill/tlbfillend/"
            "tlbbreak/tlbbreakend/pamask/kbase are required; "
            "fa/faend/faret must be all present or all absent\n");
        return -1;
    }
    if (!instruction_span(TC, TC_END, MAX_TRAP_COMMON_STEPS,
                          &trap_common_steps) ||
        !instruction_span(TK, TK_END, MAX_KERNEL_TRAP_STEPS,
                          &kernel_trap_steps) ||
        TU_CONTEXT <= TU ||
        TK_SNAPSHOT <= TK || TK_SNAPSHOT >= TK_READY ||
        TK_READY <= TK || TK_READY >= TK_END ||
        USER_RW_ESTAT <= USER_RW ||
        USER_RW_RETURN <= USER_RW_ESTAT ||
        TLB_FILL_END <= TLB_FILL ||
        TLB_BREAK_END <= TLB_BREAK ||
        (FA && (FA_END <= FA || FA_RETURN < FA || FA_RETURN >= FA_END)) ||
        ((RMETA_TOUCH_PC == 0) != (RMETA_TOUCH_PC_END == 0)) ||
        (RMETA_TOUCH_PC && RMETA_TOUCH_PC_END <= RMETA_TOUCH_PC) ||
        ((TC | TC_END | TU | TU_CONTEXT |
          TK | TK_END | TK_SNAPSHOT | TK_READY |
          USER_RW | USER_RW_ESTAT | USER_RW_RETURN |
          TLB_FILL | TLB_FILL_END | TLB_BREAK | TLB_BREAK_END |
          ESTAT_HOOK | KBASE | FA | FA_END | FA_RETURN |
          RMETA_TOUCH_PC | RMETA_TOUCH_PC_END) &
         (sizeof(uint32_t) - 1)) != 0) {
        fprintf(stderr, "la_phase1: invalid semantic symbol span/order\n");
        return -1;
    }
    TLB_FILL_PHYS = TLB_FILL & PA_MASK;
    TLB_FILL_END_PHYS = TLB_FILL_END & PA_MASK;
    TLB_BREAK_PHYS = TLB_BREAK & PA_MASK;
    TLB_BREAK_END_PHYS = TLB_BREAK_END & PA_MASK;
    counters = qemu_plugin_scoreboard_new(sizeof(struct vcpu_counters));
    kernel_tbs = g_ptr_array_new();
    trap_records = g_hash_table_new_full(NULL, NULL, NULL, g_free);
    rmeta_pages = g_hash_table_new_full(
        rmeta_key_hash, rmeta_key_equal, g_free, NULL);
    rmeta_page_records = g_ptr_array_new();
    qemu_plugin_register_vcpu_init_cb(id, init_registers);
    qemu_plugin_register_vcpu_tb_trans_cb(id, translate_tb);
    qemu_plugin_register_atexit_cb(id, plugin_exit, NULL);
    return 0;
}
