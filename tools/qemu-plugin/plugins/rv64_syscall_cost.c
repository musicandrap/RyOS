/* RV64 P0 syscall/lifecycle profiler.
 *
 * An async kernel cannot pair syscall entry/return with one pending slot per
 * vCPU: a blocked task may yield to another task or migrate before returning.
 * RISC-V __trap_from_user keeps the stable TrapContext address in sscratch;
 * __restore receives that same address in a0.  This plugin keys every inflight
 * syscall by TrapContext and therefore preserves identity across yield and
 * migration.  Instruction cost is reported only for same-vCPU pairs (an upper
 * bound that includes intervening work on that CPU); migrated calls remain in
 * the semantic count/errno/byte totals but are not assigned a false cost.
 */
#include <glib.h>
#include <inttypes.h>
#include <qemu-plugin.h>
#include <stdint.h>
#include <string.h>

QEMU_PLUGIN_EXPORT int qemu_plugin_version = QEMU_PLUGIN_VERSION;

#define MAXV 16
#define KBASE 0xffffffc000000000ULL
#define NSYS 512
#define NBUCKET 5
#define MAX_TIMELINE 4096
#define MAX_WATCH_EVENTS 256
#define MAX_PC_WATCH_EVENTS 512
#define MAX_FS_EVENTS 2048

enum {
  NR_MKNODAT = 33,
  NR_MKDIRAT = 34,
  NR_UNLINKAT = 35,
  NR_SYMLINKAT = 36,
  NR_LINKAT = 37,
  NR_UMOUNT2 = 39,
  NR_MOUNT = 40,
  NR_OPENAT = 56,
  NR_CLOSE = 57,
  NR_GETDENTS64 = 61,
  NR_LSEEK = 62,
  NR_READ = 63,
  NR_WRITE = 64,
  NR_READV = 65,
  NR_WRITEV = 66,
  NR_PREAD = 67,
  NR_PWRITE = 68,
  NR_SENDFILE = 71,
  NR_SPLICE = 76,
  NR_TEE = 77,
  NR_FSYNC = 82,
  NR_FDATASYNC = 83,
  NR_EXIT = 93,
  NR_EXIT_GROUP = 94,
  NR_FUTEX = 98,
  NR_NANOSLEEP = 101,
  NR_SCHED_YIELD = 124,
  NR_SENDTO = 206,
  NR_RECVFROM = 207,
  NR_SENDMSG = 211,
  NR_RECVMSG = 212,
  NR_BRK = 214,
  NR_MUNMAP = 215,
  NR_CLONE = 220,
  NR_EXECVE = 221,
  NR_MMAP = 222,
  NR_MPROTECT = 226,
  NR_MADVISE = 233,
  NR_WAIT4 = 260,
  NR_RENAMEAT2 = 276,
  NR_STATX = 291,
  NR_OPEN_TREE = 428,
  NR_MOVE_MOUNT = 429,
  NR_FSOPEN = 430,
  NR_FSCONFIG = 431,
  NR_FSMOUNT = 432,
  NR_FSPICK = 433,
  NR_CLONE3 = 435,
};

struct inflight {
  uint64_t sequence;
  uint64_t tcx;
  uint64_t nr;
  uint64_t args[6];
  uint64_t started;
  unsigned int vcpu;
  char mount_name[64];
  char mount_value[128];
};

struct syscall_event {
  uint64_t sequence;
  uint64_t nr;
  uint64_t args[6];
  int64_t result;
  unsigned int entry_vcpu;
  unsigned int return_vcpu;
};

struct mount_event {
  uint64_t nr;
  uint64_t args[6];
  int64_t result;
  char name[64];
  char value[128];
};

struct fd_stat {
  uint64_t key;
  uint64_t nr;
  int64_t fd;
  uint64_t calls;
  uint64_t errors;
  uint64_t requested;
  uint64_t returned;
  uint64_t same_cpu_insns;
};

struct watch_event {
  uint64_t sequence;
  uint64_t pc;
  uint64_t address;
  uint64_t value_low;
  uint64_t value_high;
  uint64_t physical;
  uint64_t tcx;
  unsigned int size;
  unsigned int vcpu;
  uint8_t kernel;
  uint8_t store;
  uint8_t phase;
};

struct pc_watch_event {
  uint64_t sequence;
  uint64_t pc;
  uint64_t tcx;
  uint64_t s0;
  uint64_t s1;
  uint64_t s2;
  uint64_t s3;
  unsigned int vcpu;
};

static uint64_t kernel_insns[MAXV];
static uint64_t syscall_enter[NSYS], syscall_exit[NSYS], syscall_error[NSYS];
static uint64_t syscall_positive_ret[NSYS], syscall_cost[NSYS];
static uint64_t syscall_cost_pairs[NSYS], syscall_migrated[NSYS];
static uint64_t io_requested[NSYS], io_returned[NSYS], io_vector_count[NSYS];
static uint64_t io_size_bucket[NSYS][NBUCKET];
static uint64_t futex_count[128], futex_error[128], futex_cost[128];
static uint64_t mmap_requested, mmap_errors, munmap_requested, munmap_errors;
static uint64_t mprotect_requested, mprotect_errors, madvise_requested,
    madvise_errors;
static uint64_t phase_begin_count, phase_end_count, phase_read_failures;
static uint64_t inflight_replaced, result_read_failures, noreturn_entries;
static uint64_t syscall_sequence, watch_address, watch_sequence;
static uint64_t watch_pc, pc_watch_sequence;
static int phase_active;

static uint64_t TU, TR;
static struct qemu_plugin_register *a0_h, *a1_h, *a2_h, *a3_h;
static struct qemu_plugin_register *a4_h, *a5_h, *a7_h, *scause_h, *sscratch_h;
static struct qemu_plugin_register *s0_h, *s1_h, *s2_h, *s3_h;
static GByteArray *register_scratch[MAXV], *memory_scratch[MAXV];
static GHashTable *inflight_by_tcx, *fd_stats;
static GPtrArray *mount_events;
static GPtrArray *fs_events;
static GPtrArray *error_events;
static GPtrArray *syscall_timeline;
/*
 * The first window explains process start-up, while the bounded ring retains
 * the calls immediately preceding a late crash.  Keeping both avoids an
 * unbounded per-syscall allocation during long stress tests.
 */
static struct syscall_event syscall_tail[MAX_TIMELINE];
static struct watch_event watch_events[MAX_WATCH_EVENTS];
static struct pc_watch_event pc_watch_events[MAX_PC_WATCH_EVENTS];
static GMutex inflight_mutex, fd_mutex, mount_mutex, fs_mutex, error_mutex,
    timeline_mutex, watch_mutex, pc_watch_mutex;

static uint64_t read_reg(unsigned int vcpu,
                         struct qemu_plugin_register *handle);

static void watch_store(unsigned int vcpu, qemu_plugin_meminfo_t info,
                        uint64_t address, void *opaque) {
  if (!watch_address)
    return;
  unsigned int shift = qemu_plugin_mem_size_shift(info);
  if (shift >= 8)
    return;
  unsigned int size = 1u << shift;
  if (address >= watch_address + sizeof(uint64_t) ||
      address + size <= watch_address)
    return;

  qemu_plugin_mem_value value = qemu_plugin_mem_get_value(info);
  struct watch_event event = {
      .sequence = __atomic_add_fetch(&watch_sequence, 1, __ATOMIC_RELAXED),
      .pc = (uint64_t)(uintptr_t)opaque,
      .address = address,
      .tcx = read_reg(vcpu, sscratch_h),
      .size = size,
      .vcpu = vcpu,
      .kernel = (uint64_t)(uintptr_t)opaque >= KBASE,
      .store = qemu_plugin_mem_is_store(info),
      .phase = __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE),
  };
  struct qemu_plugin_hwaddr *hwaddr = qemu_plugin_get_hwaddr(info, address);
  if (hwaddr && !qemu_plugin_hwaddr_is_io(hwaddr))
    event.physical = qemu_plugin_hwaddr_phys_addr(hwaddr);
  switch (value.type) {
  case QEMU_PLUGIN_MEM_VALUE_U8:
    event.value_low = value.data.u8;
    break;
  case QEMU_PLUGIN_MEM_VALUE_U16:
    event.value_low = value.data.u16;
    break;
  case QEMU_PLUGIN_MEM_VALUE_U32:
    event.value_low = value.data.u32;
    break;
  case QEMU_PLUGIN_MEM_VALUE_U64:
    event.value_low = value.data.u64;
    break;
  case QEMU_PLUGIN_MEM_VALUE_U128:
    event.value_low = value.data.u128.low;
    event.value_high = value.data.u128.high;
    break;
  }
  g_mutex_lock(&watch_mutex);
  watch_events[(event.sequence - 1) % MAX_WATCH_EVENTS] = event;
  g_mutex_unlock(&watch_mutex);
}

static void watch_instruction(unsigned int vcpu, void *opaque) {
  if (!__atomic_load_n(&phase_active, __ATOMIC_ACQUIRE))
    return;
  struct pc_watch_event event = {
      .sequence = __atomic_add_fetch(&pc_watch_sequence, 1, __ATOMIC_RELAXED),
      .pc = (uint64_t)(uintptr_t)opaque,
      .tcx = read_reg(vcpu, sscratch_h),
      .s0 = read_reg(vcpu, s0_h),
      .s1 = read_reg(vcpu, s1_h),
      .s2 = read_reg(vcpu, s2_h),
      .s3 = read_reg(vcpu, s3_h),
      .vcpu = vcpu,
  };
  g_mutex_lock(&pc_watch_mutex);
  pc_watch_events[(event.sequence - 1) % MAX_PC_WATCH_EVENTS] = event;
  g_mutex_unlock(&pc_watch_mutex);
}

static uint64_t read_reg(unsigned int vcpu,
                         struct qemu_plugin_register *handle) {
  if (vcpu >= MAXV || !handle || !register_scratch[vcpu])
    return 0;
  GByteArray *bytes = register_scratch[vcpu];
  g_byte_array_set_size(bytes, 0);
  qemu_plugin_read_register(handle, bytes);
  uint64_t value = 0;
  if (bytes->len >= sizeof(value))
    memcpy(&value, bytes->data, sizeof(value));
  else if (bytes->len)
    memcpy(&value, bytes->data, bytes->len);
  return value;
}

static gboolean read_u64(unsigned int vcpu, uint64_t address, uint64_t *value) {
  if (vcpu >= MAXV || !memory_scratch[vcpu])
    return FALSE;
  GByteArray *bytes = memory_scratch[vcpu];
  g_byte_array_set_size(bytes, 0);
  if (!qemu_plugin_read_memory_vaddr(address, bytes, sizeof(*value)) ||
      bytes->len != sizeof(*value))
    return FALSE;
  memcpy(value, bytes->data, sizeof(*value));
  return TRUE;
}

static void read_guest_cstr(unsigned int vcpu, uint64_t address, char *output,
                            size_t capacity) {
  if (!output || capacity == 0)
    return;
  output[0] = '\0';
  if (vcpu >= MAXV || !address || !memory_scratch[vcpu])
    return;
  for (size_t offset = 0; offset + 1 < capacity; ++offset) {
    GByteArray *bytes = memory_scratch[vcpu];
    g_byte_array_set_size(bytes, 0);
    if (!qemu_plugin_read_memory_vaddr(address + offset, bytes, 1) ||
        bytes->len != 1) {
      if (offset == 0)
        g_strlcpy(output, "<unreadable>", capacity);
      return;
    }
    output[offset] = (char)bytes->data[0];
    output[offset + 1] = '\0';
    if (output[offset] == '\0')
      return;
  }
}

static gboolean is_mount_syscall(uint64_t nr) {
  return nr == NR_MOUNT || nr == NR_UMOUNT2 || nr == NR_OPEN_TREE ||
         nr == NR_MOVE_MOUNT || nr == NR_FSOPEN || nr == NR_FSCONFIG ||
         nr == NR_FSMOUNT || nr == NR_FSPICK;
}

static gboolean is_fs_path_syscall(uint64_t nr) {
  return nr == NR_MKNODAT || nr == NR_MKDIRAT || nr == NR_UNLINKAT ||
         nr == NR_SYMLINKAT || nr == NR_LINKAT || nr == NR_OPENAT ||
         nr == NR_GETDENTS64 || nr == 79 || nr == NR_RENAMEAT2 ||
         nr == NR_STATX;
}

static void vcpu_init(qemu_plugin_id_t id, unsigned int vcpu) {
  if (vcpu < MAXV) {
    if (!register_scratch[vcpu])
      register_scratch[vcpu] = g_byte_array_sized_new(8);
    if (!memory_scratch[vcpu])
      memory_scratch[vcpu] = g_byte_array_sized_new(256);
  }
  if (a7_h && scause_h && sscratch_h)
    return;
  GArray *registers = qemu_plugin_get_registers();
  if (!registers)
    return;
  for (guint i = 0; i < registers->len; ++i) {
    qemu_plugin_reg_descriptor *desc =
        &g_array_index(registers, qemu_plugin_reg_descriptor, i);
    if (!desc->name)
      continue;
    if (!strcmp(desc->name, "a0"))
      a0_h = desc->handle;
    else if (!strcmp(desc->name, "a1"))
      a1_h = desc->handle;
    else if (!strcmp(desc->name, "a2"))
      a2_h = desc->handle;
    else if (!strcmp(desc->name, "a3"))
      a3_h = desc->handle;
    else if (!strcmp(desc->name, "a4"))
      a4_h = desc->handle;
    else if (!strcmp(desc->name, "a5"))
      a5_h = desc->handle;
    else if (!strcmp(desc->name, "a7"))
      a7_h = desc->handle;
    else if (!strcmp(desc->name, "scause"))
      scause_h = desc->handle;
    else if (!strcmp(desc->name, "sscratch"))
      sscratch_h = desc->handle;
    else if (!strcmp(desc->name, "s0"))
      s0_h = desc->handle;
    else if (!strcmp(desc->name, "s1"))
      s1_h = desc->handle;
    else if (!strcmp(desc->name, "s2"))
      s2_h = desc->handle;
    else if (!strcmp(desc->name, "s3"))
      s3_h = desc->handle;
  }
  g_array_free(registers, TRUE);
}

static int starts_with(const uint8_t *buffer, size_t length,
                       const char *prefix) {
  size_t prefix_length = strlen(prefix);
  return length >= prefix_length && !memcmp(buffer, prefix, prefix_length);
}

static void observe_phase_boundary(unsigned int vcpu) {
  static const char begin[] = "[RYOS-OBS BEGIN] ";
  static const char end[] = "[RYOS-OBS END] ";
  uint64_t fd = read_reg(vcpu, a0_h);
  uint64_t address = read_reg(vcpu, a1_h);
  uint64_t length = read_reg(vcpu, a2_h);
  if (vcpu >= MAXV || fd != 1 || length == 0 || length > 256 ||
      !memory_scratch[vcpu])
    return;
  GByteArray *bytes = memory_scratch[vcpu];
  g_byte_array_set_size(bytes, 0);
  if (!qemu_plugin_read_memory_vaddr(address, bytes, length) ||
      bytes->len != length) {
    __atomic_fetch_add(&phase_read_failures, 1, __ATOMIC_RELAXED);
    return;
  }
  if (starts_with(bytes->data, bytes->len, begin)) {
    __atomic_fetch_add(&phase_begin_count, 1, __ATOMIC_RELAXED);
    __atomic_store_n(&phase_active, 1, __ATOMIC_RELEASE);
  } else if (starts_with(bytes->data, bytes->len, end)) {
    __atomic_fetch_add(&phase_end_count, 1, __ATOMIC_RELAXED);
    __atomic_store_n(&phase_active, 0, __ATOMIC_RELEASE);
  }
}

static gboolean is_io_syscall(uint64_t nr) {
  switch (nr) {
  case NR_READ:
  case NR_WRITE:
  case NR_READV:
  case NR_WRITEV:
  case NR_PREAD:
  case NR_PWRITE:
  case NR_SENDFILE:
  case NR_SPLICE:
  case NR_TEE:
  case NR_SENDTO:
  case NR_RECVFROM:
  case NR_SENDMSG:
  case NR_RECVMSG:
    return TRUE;
  default:
    return FALSE;
  }
}

static gboolean byte_request(uint64_t nr) {
  switch (nr) {
  case NR_READ:
  case NR_WRITE:
  case NR_PREAD:
  case NR_PWRITE:
  case NR_SENDTO:
  case NR_RECVFROM:
    return TRUE;
  default:
    return FALSE;
  }
}

static unsigned int size_bucket(uint64_t length) {
  if (length <= 64)
    return 0;
  if (length <= 4096)
    return 1;
  if (length <= 65536)
    return 2;
  if (length <= 1048576)
    return 3;
  return 4;
}

static void update_fd_stat(const struct inflight *call, gboolean error,
                           uint64_t returned, uint64_t cost) {
  if (!is_io_syscall(call->nr))
    return;
  uint64_t key = ((call->nr & 0xffffu) << 32) | (call->args[0] & 0xffffffffu);
  g_mutex_lock(&fd_mutex);
  struct fd_stat *stat =
      g_hash_table_lookup(fd_stats, (gpointer)(uintptr_t)key);
  if (!stat) {
    stat = g_new0(struct fd_stat, 1);
    stat->key = key;
    stat->nr = call->nr;
    stat->fd = (int64_t)call->args[0];
    g_hash_table_insert(fd_stats, (gpointer)(uintptr_t)key, stat);
  }
  ++stat->calls;
  if (error)
    ++stat->errors;
  if (byte_request(call->nr))
    stat->requested += call->args[2];
  stat->returned += returned;
  stat->same_cpu_insns += cost;
  g_mutex_unlock(&fd_mutex);
}

static void syscall_entry(unsigned int vcpu, void *opaque) {
  if (vcpu >= MAXV)
    return;
  uint64_t cause = read_reg(vcpu, scause_h);
  if (!(cause >> 63) && cause == 8 && read_reg(vcpu, a7_h) == NR_WRITE)
    observe_phase_boundary(vcpu);
  if (!__atomic_load_n(&phase_active, __ATOMIC_ACQUIRE) || (cause >> 63) ||
      cause != 8)
    return;

  uint64_t original_nr = read_reg(vcpu, a7_h);
  uint64_t nr = original_nr < NSYS ? original_nr : NSYS - 1;
  __atomic_fetch_add(&syscall_enter[nr], 1, __ATOMIC_RELAXED);
  if (original_nr == NR_EXIT || original_nr == NR_EXIT_GROUP) {
    __atomic_fetch_add(&noreturn_entries, 1, __ATOMIC_RELAXED);
    return;
  }

  struct inflight *call = g_new0(struct inflight, 1);
  call->sequence = __atomic_add_fetch(&syscall_sequence, 1, __ATOMIC_RELAXED);
  call->tcx = read_reg(vcpu, sscratch_h);
  call->nr = nr;
  call->args[0] = read_reg(vcpu, a0_h);
  call->args[1] = read_reg(vcpu, a1_h);
  call->args[2] = read_reg(vcpu, a2_h);
  call->args[3] = read_reg(vcpu, a3_h);
  call->args[4] = read_reg(vcpu, a4_h);
  call->args[5] = read_reg(vcpu, a5_h);
  call->started = kernel_insns[vcpu];
  call->vcpu = vcpu;

  if (nr == NR_MOUNT) {
    read_guest_cstr(vcpu, call->args[1], call->mount_name,
                    sizeof(call->mount_name));
    read_guest_cstr(vcpu, call->args[2], call->mount_value,
                    sizeof(call->mount_value));
  } else if (nr == NR_UMOUNT2 || nr == NR_FSOPEN) {
    read_guest_cstr(vcpu, call->args[0], call->mount_name,
                    sizeof(call->mount_name));
  } else if (nr == NR_OPEN_TREE || nr == NR_FSPICK) {
    read_guest_cstr(vcpu, call->args[1], call->mount_name,
                    sizeof(call->mount_name));
  } else if (nr == NR_MOVE_MOUNT) {
    read_guest_cstr(vcpu, call->args[1], call->mount_name,
                    sizeof(call->mount_name));
    read_guest_cstr(vcpu, call->args[3], call->mount_value,
                    sizeof(call->mount_value));
  } else if (nr == NR_FSCONFIG) {
    read_guest_cstr(vcpu, call->args[2], call->mount_name,
                    sizeof(call->mount_name));
    if (call->args[1] == 1 || call->args[1] == 3 || call->args[1] == 4)
      read_guest_cstr(vcpu, call->args[3], call->mount_value,
                      sizeof(call->mount_value));
  } else if (nr == NR_MKNODAT || nr == NR_MKDIRAT ||
             nr == NR_UNLINKAT || nr == NR_OPENAT || nr == NR_STATX ||
             nr == 79) {
    read_guest_cstr(vcpu, call->args[1], call->mount_name,
                    sizeof(call->mount_name));
  } else if (nr == NR_SYMLINKAT) {
    read_guest_cstr(vcpu, call->args[0], call->mount_name,
                    sizeof(call->mount_name));
    read_guest_cstr(vcpu, call->args[2], call->mount_value,
                    sizeof(call->mount_value));
  } else if (nr == NR_LINKAT || nr == NR_RENAMEAT2) {
    read_guest_cstr(vcpu, call->args[1], call->mount_name,
                    sizeof(call->mount_name));
    read_guest_cstr(vcpu, call->args[3], call->mount_value,
                    sizeof(call->mount_value));
  } else if (nr == 48 || nr == 49) {
    read_guest_cstr(vcpu, call->args[1], call->mount_name,
                    sizeof(call->mount_name));
  }

  if (nr == NR_FUTEX) {
    unsigned int op = call->args[1] & 0x7f;
    __atomic_fetch_add(&futex_count[op], 1, __ATOMIC_RELAXED);
  }
  if (byte_request(nr)) {
    __atomic_fetch_add(&io_requested[nr], call->args[2], __ATOMIC_RELAXED);
    __atomic_fetch_add(&io_size_bucket[nr][size_bucket(call->args[2])], 1,
                       __ATOMIC_RELAXED);
  } else if (nr == NR_READV || nr == NR_WRITEV) {
    __atomic_fetch_add(&io_vector_count[nr], call->args[2], __ATOMIC_RELAXED);
  }
  if (nr == NR_MMAP)
    __atomic_fetch_add(&mmap_requested, call->args[1], __ATOMIC_RELAXED);
  else if (nr == NR_MUNMAP)
    __atomic_fetch_add(&munmap_requested, call->args[1], __ATOMIC_RELAXED);
  else if (nr == NR_MPROTECT)
    __atomic_fetch_add(&mprotect_requested, call->args[1], __ATOMIC_RELAXED);
  else if (nr == NR_MADVISE)
    __atomic_fetch_add(&madvise_requested, call->args[1], __ATOMIC_RELAXED);

  g_mutex_lock(&inflight_mutex);
  if (g_hash_table_lookup(inflight_by_tcx, (gpointer)(uintptr_t)call->tcx))
    ++inflight_replaced;
  g_hash_table_replace(inflight_by_tcx, (gpointer)(uintptr_t)call->tcx, call);
  g_mutex_unlock(&inflight_mutex);
}

static void syscall_return(unsigned int vcpu, void *opaque) {
  if (vcpu >= MAXV)
    return;
  uint64_t tcx = read_reg(vcpu, a0_h);
  g_mutex_lock(&inflight_mutex);
  struct inflight *call =
      g_hash_table_lookup(inflight_by_tcx, (gpointer)(uintptr_t)tcx);
  if (call)
    g_hash_table_steal(inflight_by_tcx, (gpointer)(uintptr_t)tcx);
  g_mutex_unlock(&inflight_mutex);
  if (!call)
    return; /* restore after a non-syscall trap */

  uint64_t raw_result = 0;
  if (!read_u64(vcpu, tcx + 10 * sizeof(uint64_t), &raw_result)) {
    __atomic_fetch_add(&result_read_failures, 1, __ATOMIC_RELAXED);
    g_free(call);
    return;
  }
  int64_t result = (int64_t)raw_result;
  gboolean error = result < 0 && result >= -4095;
  uint64_t returned = !error && result > 0 ? (uint64_t)result : 0;
  uint64_t cost = 0;
  struct syscall_event snapshot = {
      .sequence = call->sequence,
      .nr = call->nr,
      .result = result,
      .entry_vcpu = call->vcpu,
      .return_vcpu = vcpu,
  };
  memcpy(snapshot.args, call->args, sizeof(snapshot.args));
  g_mutex_lock(&timeline_mutex);
  syscall_tail[call->sequence % MAX_TIMELINE] = snapshot;
  if (call->sequence <= MAX_TIMELINE) {
    struct syscall_event *event = g_new(struct syscall_event, 1);
    *event = snapshot;
    g_ptr_array_add(syscall_timeline, event);
  }
  g_mutex_unlock(&timeline_mutex);
  __atomic_fetch_add(&syscall_exit[call->nr], 1, __ATOMIC_RELAXED);
  if (error)
    __atomic_fetch_add(&syscall_error[call->nr], 1, __ATOMIC_RELAXED);
  else
    __atomic_fetch_add(&syscall_positive_ret[call->nr], returned,
                       __ATOMIC_RELAXED);
  if (call->vcpu == vcpu) {
    cost = kernel_insns[vcpu] - call->started;
    __atomic_fetch_add(&syscall_cost[call->nr], cost, __ATOMIC_RELAXED);
    __atomic_fetch_add(&syscall_cost_pairs[call->nr], 1, __ATOMIC_RELAXED);
  } else {
    __atomic_fetch_add(&syscall_migrated[call->nr], 1, __ATOMIC_RELAXED);
  }
  if (is_io_syscall(call->nr))
    __atomic_fetch_add(&io_returned[call->nr], returned, __ATOMIC_RELAXED);
  if (call->nr == NR_FUTEX) {
    unsigned int op = call->args[1] & 0x7f;
    if (error)
      __atomic_fetch_add(&futex_error[op], 1, __ATOMIC_RELAXED);
    __atomic_fetch_add(&futex_cost[op], cost, __ATOMIC_RELAXED);
  }
  if (error) {
    if (call->nr == NR_MMAP)
      __atomic_fetch_add(&mmap_errors, 1, __ATOMIC_RELAXED);
    else if (call->nr == NR_MUNMAP)
      __atomic_fetch_add(&munmap_errors, 1, __ATOMIC_RELAXED);
    else if (call->nr == NR_MPROTECT)
      __atomic_fetch_add(&mprotect_errors, 1, __ATOMIC_RELAXED);
    else if (call->nr == NR_MADVISE)
      __atomic_fetch_add(&madvise_errors, 1, __ATOMIC_RELAXED);
  }
  if (is_mount_syscall(call->nr)) {
    struct mount_event *event = g_new0(struct mount_event, 1);
    event->nr = call->nr;
    memcpy(event->args, call->args, sizeof(event->args));
    event->result = result;
    g_strlcpy(event->name, call->mount_name, sizeof(event->name));
    g_strlcpy(event->value, call->mount_value, sizeof(event->value));
    g_mutex_lock(&mount_mutex);
    if (mount_events->len < 512)
      g_ptr_array_add(mount_events, event);
    else
      g_free(event);
    g_mutex_unlock(&mount_mutex);
  }
  if (is_fs_path_syscall(call->nr)) {
    struct mount_event *event = g_new0(struct mount_event, 1);
    event->nr = call->nr;
    memcpy(event->args, call->args, sizeof(event->args));
    event->result = result;
    g_strlcpy(event->name, call->mount_name, sizeof(event->name));
    g_strlcpy(event->value, call->mount_value, sizeof(event->value));
    g_mutex_lock(&fs_mutex);
    if (fs_events->len < MAX_FS_EVENTS)
      g_ptr_array_add(fs_events, event);
    else
      g_free(event);
    g_mutex_unlock(&fs_mutex);
  }
  if (error) {
    struct mount_event *event = g_new0(struct mount_event, 1);
    event->nr = call->nr;
    memcpy(event->args, call->args, sizeof(event->args));
    event->result = result;
    g_strlcpy(event->name, call->mount_name, sizeof(event->name));
    g_strlcpy(event->value, call->mount_value, sizeof(event->value));
    g_mutex_lock(&error_mutex);
    if (error_events->len < 512)
      g_ptr_array_add(error_events, event);
    else
      g_free(event);
    g_mutex_unlock(&error_mutex);
  }
  update_fd_stat(call, error, returned, cost);
  g_free(call);
}

struct translated_block {
  uint32_t insns;
  uint8_t kernel;
};

static void block_exec(unsigned int vcpu, void *opaque) {
  struct translated_block *block = opaque;
  if (vcpu < MAXV && block->kernel &&
      __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE))
    kernel_insns[vcpu] += block->insns;
}

static void block_translate(qemu_plugin_id_t id, struct qemu_plugin_tb *tb) {
  uint64_t address = qemu_plugin_tb_vaddr(tb);
  size_t count = qemu_plugin_tb_n_insns(tb);
  struct translated_block *block = g_new0(struct translated_block, 1);
  block->insns = (uint32_t)count;
  block->kernel = address >= KBASE;
  qemu_plugin_register_vcpu_tb_exec_cb(tb, block_exec, QEMU_PLUGIN_CB_NO_REGS,
                                       block);
  for (size_t i = 0; i < count; ++i) {
    struct qemu_plugin_insn *insn = qemu_plugin_tb_get_insn(tb, i);
    uint64_t pc = qemu_plugin_insn_vaddr(insn);
    if (pc == TU)
      qemu_plugin_register_vcpu_insn_exec_cb(insn, syscall_entry,
                                             QEMU_PLUGIN_CB_R_REGS, NULL);
    if (pc == TR)
      qemu_plugin_register_vcpu_insn_exec_cb(insn, syscall_return,
                                             QEMU_PLUGIN_CB_R_REGS, NULL);
    if (watch_address)
      qemu_plugin_register_vcpu_mem_cb(insn, watch_store,
                                       QEMU_PLUGIN_CB_R_REGS,
                                       QEMU_PLUGIN_MEM_RW,
                                       (void *)(uintptr_t)pc);
    if (watch_pc && pc >= watch_pc && pc < watch_pc + 64)
      qemu_plugin_register_vcpu_insn_exec_cb(
          insn, watch_instruction, QEMU_PLUGIN_CB_R_REGS,
          (void *)(uintptr_t)pc);
  }
}

static gint compare_syscalls(gconstpointer left, gconstpointer right) {
  int a = *(const int *)left, b = *(const int *)right;
  uint64_t wa = syscall_cost[a] + syscall_enter[a];
  uint64_t wb = syscall_cost[b] + syscall_enter[b];
  return (wb > wa) - (wb < wa);
}

static gint compare_fd_stats(gconstpointer left, gconstpointer right) {
  const struct fd_stat *a = *(struct fd_stat *const *)left;
  const struct fd_stat *b = *(struct fd_stat *const *)right;
  return (b->calls > a->calls) - (b->calls < a->calls);
}

static gint compare_syscall_events(gconstpointer left, gconstpointer right) {
  const struct syscall_event *a = *(struct syscall_event *const *)left;
  const struct syscall_event *b = *(struct syscall_event *const *)right;
  return (a->sequence > b->sequence) - (a->sequence < b->sequence);
}

static void print_named(GString *out, const char *name, unsigned int nr) {
  g_string_append_printf(
      out,
      "%-10s nr=%3u enter=%" PRIu64 " exit=%" PRIu64 " err=%" PRIu64
      " migrated=%" PRIu64 " insn=%" PRIu64 "\n",
      name, nr, syscall_enter[nr], syscall_exit[nr], syscall_error[nr],
      syscall_migrated[nr], syscall_cost[nr]);
}

static void plugin_exit(qemu_plugin_id_t id, void *opaque) {
  uint64_t pending_by_nr[NSYS] = {0};
  struct inflight pending_detail[64];
  guint pending_detail_count = 0;
  g_mutex_lock(&inflight_mutex);
  guint pending = g_hash_table_size(inflight_by_tcx);
  GHashTableIter pending_iter;
  gpointer pending_value;
  g_hash_table_iter_init(&pending_iter, inflight_by_tcx);
  while (g_hash_table_iter_next(&pending_iter, NULL, &pending_value)) {
    const struct inflight *call = pending_value;
    if (call->nr < NSYS)
      ++pending_by_nr[call->nr];
    if (pending_detail_count < G_N_ELEMENTS(pending_detail))
      pending_detail[pending_detail_count++] = *call;
  }
  g_mutex_unlock(&inflight_mutex);
  uint64_t total_enter = 0, total_exit = 0, total_migrated = 0;
  for (int nr = 0; nr < NSYS; ++nr) {
    total_enter += syscall_enter[nr];
    total_exit += syscall_exit[nr];
    total_migrated += syscall_migrated[nr];
  }

  g_autoptr(GString) out =
      g_string_new("\n===== [RV64 P0 SYSCALL / LIFECYCLE] =====\n");
  g_string_append_printf(out,
                         "OBS_COST_WINDOW begin=%" PRIu64 " end=%" PRIu64
                         " read_failures=%" PRIu64 " active=%d\n",
                         phase_begin_count, phase_end_count,
                         phase_read_failures,
                         __atomic_load_n(&phase_active, __ATOMIC_ACQUIRE));
  g_string_append_printf(
      out,
      "SYSCALL_PAIRING enter=%" PRIu64 " exit=%" PRIu64 " noreturn=%" PRIu64
      " pending=%u replaced=%" PRIu64 " migrated=%" PRIu64
      " result_read_failures=%" PRIu64 "\n",
      total_enter, total_exit, noreturn_entries, pending, inflight_replaced,
      total_migrated, result_read_failures);
  if (pending) {
    g_string_append(out, "[PENDING BY SYSCALL] nr count\n");
    for (unsigned int nr = 0; nr < NSYS; ++nr)
      if (pending_by_nr[nr])
        g_string_append_printf(out, "%3u %" PRIu64 "\n", nr,
                               pending_by_nr[nr]);
    g_string_append(out, "[PENDING DETAIL] sequence nr entry-vcpu tcx args[0..2]\n");
    for (guint i = 0; i < pending_detail_count; ++i) {
      const struct inflight *call = &pending_detail[i];
      g_string_append_printf(
          out, "%" PRIu64 " %" PRIu64 " %u 0x%" PRIx64
               " 0x%" PRIx64 " 0x%" PRIx64 " 0x%" PRIx64 "\n",
          call->sequence, call->nr, call->vcpu, call->tcx, call->args[0],
          call->args[1], call->args[2]);
    }
  }

  GArray *order = g_array_new(FALSE, FALSE, sizeof(int));
  for (int nr = 0; nr < NSYS; ++nr)
    if (syscall_enter[nr])
      g_array_append_val(order, nr);
  g_array_sort(order, compare_syscalls);
  g_string_append(out, "\n[SYSCALL TOP] nr enter exit error migrated paired "
                       "total-insn avg-insn positive-ret\n");
  for (guint i = 0; i < order->len && i < 50; ++i) {
    int nr = g_array_index(order, int, i);
    uint64_t pairs = syscall_cost_pairs[nr];
    g_string_append_printf(
        out,
        "%3d %10" PRIu64 " %10" PRIu64 " %8" PRIu64 " %8" PRIu64 " %8" PRIu64
        " %14" PRIu64 " %10" PRIu64 " %14" PRIu64 "\n",
        nr, syscall_enter[nr], syscall_exit[nr], syscall_error[nr],
        syscall_migrated[nr], pairs, syscall_cost[nr],
        pairs ? syscall_cost[nr] / pairs : 0, syscall_positive_ret[nr]);
  }
  g_array_free(order, TRUE);

  g_string_append(out, "\n[IO BY SYSCALL] nr calls errors requested-bytes "
                       "returned-bytes vectors buckets<=64/4K/64K/1M/>1M\n");
  for (int nr = 0; nr < NSYS; ++nr) {
    if (!is_io_syscall(nr) || !syscall_enter[nr])
      continue;
    g_string_append_printf(
        out,
        "%3d %10" PRIu64 " %8" PRIu64 " %15" PRIu64 " %14" PRIu64 " %10" PRIu64
        "  %" PRIu64 "/%" PRIu64 "/%" PRIu64 "/%" PRIu64 "/%" PRIu64 "\n",
        nr, syscall_enter[nr], syscall_error[nr], io_requested[nr],
        io_returned[nr], io_vector_count[nr], io_size_bucket[nr][0],
        io_size_bucket[nr][1], io_size_bucket[nr][2], io_size_bucket[nr][3],
        io_size_bucket[nr][4]);
  }

  g_mutex_lock(&fd_mutex);
  GList *values = g_hash_table_get_values(fd_stats);
  GPtrArray *fd_order = g_ptr_array_new();
  for (GList *node = values; node; node = node->next)
    g_ptr_array_add(fd_order, node->data);
  g_list_free(values);
  g_ptr_array_sort(fd_order, compare_fd_stats);
  g_string_append(out, "\n[IO BY FD TOP40] nr fd calls errors requested "
                       "returned same-cpu-insn\n");
  for (guint i = 0; i < fd_order->len && i < 40; ++i) {
    struct fd_stat *stat = g_ptr_array_index(fd_order, i);
    g_string_append_printf(out,
                           "%3" PRIu64 " %6" PRId64 " %10" PRIu64 " %8" PRIu64
                           " %14" PRIu64 " %14" PRIu64 " %14" PRIu64 "\n",
                           stat->nr, stat->fd, stat->calls, stat->errors,
                           stat->requested, stat->returned,
                           stat->same_cpu_insns);
  }
  g_ptr_array_free(fd_order, TRUE);
  g_mutex_unlock(&fd_mutex);

  g_string_append(out, "\n[FUTEX OPS] op calls errors same-cpu-insn\n");
  for (unsigned int op = 0; op < 128; ++op)
    if (futex_count[op])
      g_string_append_printf(
          out, "%3u %10" PRIu64 " %8" PRIu64 " %14" PRIu64 "\n", op,
          futex_count[op], futex_error[op], futex_cost[op]);

  g_string_append_printf(out,
                         "\n[MEMORY] mmap_bytes=%" PRIu64 " mmap_err=%" PRIu64
                         " munmap_bytes=%" PRIu64 " munmap_err=%" PRIu64
                         " mprotect_bytes=%" PRIu64 " mprotect_err=%" PRIu64
                         " madvise_bytes=%" PRIu64 " madvise_err=%" PRIu64 "\n",
                         mmap_requested, mmap_errors, munmap_requested,
                         munmap_errors, mprotect_requested, mprotect_errors,
                         madvise_requested, madvise_errors);
  g_mutex_lock(&mount_mutex);
  g_string_append(
      out, "\n[MOUNT API EVENTS] nr result a0 a1 a2 a3 a4 a5 name value\n");
  for (guint i = 0; i < mount_events->len; ++i) {
    const struct mount_event *event = g_ptr_array_index(mount_events, i);
    g_string_append_printf(
        out,
        "%3" PRIu64 " %6" PRId64 " %#" PRIx64 " %#" PRIx64 " %#" PRIx64
        " %#" PRIx64 " %#" PRIx64 " %#" PRIx64 " name=\"%s\" value=\"%s\"\n",
        event->nr, event->result, event->args[0], event->args[1],
        event->args[2], event->args[3], event->args[4], event->args[5],
        event->name, event->value);
  }
  g_mutex_unlock(&mount_mutex);
  g_mutex_lock(&fs_mutex);
  g_string_append(out,
                  "\n[FS PATH EVENTS] nr result a0 a1 a2 a3 name value\n");
  for (guint i = 0; i < fs_events->len; ++i) {
    const struct mount_event *event = g_ptr_array_index(fs_events, i);
    g_string_append_printf(
        out,
        "%3" PRIu64 " %6" PRId64 " %#" PRIx64 " %#" PRIx64
        " %#" PRIx64 " %#" PRIx64 " name=\"%s\" value=\"%s\"\n",
        event->nr, event->result, event->args[0], event->args[1],
        event->args[2], event->args[3], event->name, event->value);
  }
  g_mutex_unlock(&fs_mutex);
  g_mutex_lock(&error_mutex);
  g_string_append(
      out, "\n[SYSCALL ERROR EVENTS] nr result a0 a1 a2 a3 a4 a5 path\n");
  for (guint i = 0; i < error_events->len; ++i) {
    const struct mount_event *event = g_ptr_array_index(error_events, i);
    g_string_append_printf(out,
                           "%3" PRIu64 " %6" PRId64 " %#" PRIx64 " %#" PRIx64
                           " %#" PRIx64 " %#" PRIx64 " %#" PRIx64 " %#" PRIx64
                           " path=\"%s\"\n",
                           event->nr, event->result, event->args[0],
                           event->args[1], event->args[2], event->args[3],
                           event->args[4], event->args[5], event->name);
  }
  g_mutex_unlock(&error_mutex);
  g_mutex_lock(&watch_mutex);
  unsigned int retained = watch_sequence < MAX_WATCH_EVENTS
                              ? (unsigned int)watch_sequence
                              : MAX_WATCH_EVENTS;
  g_string_append_printf(
      out,
      "\n[MEMORY WATCHPOINT] address=%#" PRIx64 " matches=%" PRIu64
      " retained=%u\nseq pc address physical tcx size value_low value_high cpu kernel store phase\n",
      watch_address, watch_sequence, retained);
  uint64_t first_watch = watch_sequence > MAX_WATCH_EVENTS
                             ? watch_sequence - MAX_WATCH_EVENTS + 1
                             : 1;
  for (uint64_t sequence = first_watch; sequence <= watch_sequence; ++sequence) {
    const struct watch_event *event =
        &watch_events[(sequence - 1) % MAX_WATCH_EVENTS];
    if (event->sequence != sequence)
      continue;
    g_string_append_printf(
        out,
        "%4" PRIu64 " %#" PRIx64 " %#" PRIx64 " %#" PRIx64
        " %#" PRIx64 " %u %#" PRIx64 " %#" PRIx64 " %u %u %u %u\n",
        event->sequence, event->pc, event->address, event->physical,
        event->tcx, event->size, event->value_low, event->value_high,
        event->vcpu, event->kernel, event->store, event->phase);
  }
  g_mutex_unlock(&watch_mutex);
  g_mutex_lock(&pc_watch_mutex);
  unsigned int pc_retained = pc_watch_sequence < MAX_PC_WATCH_EVENTS
                                 ? (unsigned int)pc_watch_sequence
                                 : MAX_PC_WATCH_EVENTS;
  g_string_append_printf(
      out,
      "\n[PC REGISTER WATCH] start=%#" PRIx64 " matches=%" PRIu64
      " retained=%u\nseq pc tcx s0 s1 s2 s3 cpu\n",
      watch_pc, pc_watch_sequence, pc_retained);
  uint64_t first_pc_watch = pc_watch_sequence > MAX_PC_WATCH_EVENTS
                                ? pc_watch_sequence - MAX_PC_WATCH_EVENTS + 1
                                : 1;
  for (uint64_t sequence = first_pc_watch; sequence <= pc_watch_sequence;
       ++sequence) {
    const struct pc_watch_event *event =
        &pc_watch_events[(sequence - 1) % MAX_PC_WATCH_EVENTS];
    if (event->sequence != sequence)
      continue;
    g_string_append_printf(
        out,
        "%4" PRIu64 " %#" PRIx64 " %#" PRIx64 " %#" PRIx64
        " %#" PRIx64 " %#" PRIx64 " %#" PRIx64 " %u\n",
        event->sequence, event->pc, event->tcx, event->s0, event->s1,
        event->s2, event->s3, event->vcpu);
  }
  g_mutex_unlock(&pc_watch_mutex);
  g_mutex_lock(&timeline_mutex);
  g_ptr_array_sort(syscall_timeline, compare_syscall_events);
  g_string_append(out, "\n[SYSCALL TIMELINE FIRST4096] seq nr result entry_cpu "
                       "return_cpu a0 a1 a2 a3 a4 a5\n");
  for (guint i = 0; i < syscall_timeline->len; ++i) {
    const struct syscall_event *event = g_ptr_array_index(syscall_timeline, i);
    g_string_append_printf(out,
                           "%6" PRIu64 " %3" PRIu64 " %6" PRId64 " %3u %3u"
                           " %#" PRIx64 " %#" PRIx64 " %#" PRIx64 " %#" PRIx64
                           " %#" PRIx64 " %#" PRIx64 "\n",
                           event->sequence, event->nr, event->result,
                           event->entry_vcpu, event->return_vcpu,
                           event->args[0], event->args[1], event->args[2],
                           event->args[3], event->args[4], event->args[5]);
  }
  g_string_append(out, "\n[SYSCALL TIMELINE LAST4096] seq nr result entry_cpu "
                       "return_cpu a0 a1 a2 a3 a4 a5\n");
  uint64_t last_sequence = __atomic_load_n(&syscall_sequence, __ATOMIC_ACQUIRE);
  uint64_t first_tail =
      last_sequence > MAX_TIMELINE ? last_sequence - MAX_TIMELINE + 1 : 1;
  for (uint64_t sequence = first_tail; sequence <= last_sequence; ++sequence) {
    const struct syscall_event *event = &syscall_tail[sequence % MAX_TIMELINE];
    /* A no-return or unreadable-result call has no completed snapshot. */
    if (event->sequence != sequence)
      continue;
    g_string_append_printf(out,
                           "%6" PRIu64 " %3" PRIu64 " %6" PRId64 " %3u %3u"
                           " %#" PRIx64 " %#" PRIx64 " %#" PRIx64 " %#" PRIx64
                           " %#" PRIx64 " %#" PRIx64 "\n",
                           event->sequence, event->nr, event->result,
                           event->entry_vcpu, event->return_vcpu,
                           event->args[0], event->args[1], event->args[2],
                           event->args[3], event->args[4], event->args[5]);
  }
  g_mutex_unlock(&timeline_mutex);
  g_string_append(out, "\n[LIFECYCLE]\n");
  print_named(out, "clone", NR_CLONE);
  print_named(out, "clone3", NR_CLONE3);
  print_named(out, "execve", NR_EXECVE);
  print_named(out, "wait4", NR_WAIT4);
  print_named(out, "exit", NR_EXIT);
  print_named(out, "exit_group", NR_EXIT_GROUP);
  print_named(out, "futex", NR_FUTEX);
  print_named(out, "sched_yield", NR_SCHED_YIELD);
  print_named(out, "nanosleep", NR_NANOSLEEP);
  print_named(out, "openat", NR_OPENAT);
  print_named(out, "close", NR_CLOSE);
  print_named(out, "mmap", NR_MMAP);
  print_named(out, "munmap", NR_MUNMAP);
  print_named(out, "mprotect", NR_MPROTECT);
  print_named(out, "madvise", NR_MADVISE);
  print_named(out, "fsync", NR_FSYNC);
  print_named(out, "fdatasync", NR_FDATASYNC);
  print_named(out, "statx", NR_STATX);
  print_named(out, "brk", NR_BRK);
  print_named(out, "lseek", NR_LSEEK);
  qemu_plugin_outs(out->str);

  for (int vcpu = 0; vcpu < MAXV; ++vcpu) {
    if (register_scratch[vcpu])
      g_byte_array_free(register_scratch[vcpu], TRUE);
    if (memory_scratch[vcpu])
      g_byte_array_free(memory_scratch[vcpu], TRUE);
  }
  g_hash_table_destroy(inflight_by_tcx);
  g_hash_table_destroy(fd_stats);
  g_ptr_array_free(mount_events, TRUE);
  g_ptr_array_free(fs_events, TRUE);
  g_ptr_array_free(error_events, TRUE);
  g_ptr_array_free(syscall_timeline, TRUE);
}

QEMU_PLUGIN_EXPORT int qemu_plugin_install(qemu_plugin_id_t id,
                                           const qemu_info_t *info, int argc,
                                           char **argv) {
  for (int i = 0; i < argc; ++i) {
    if (!strncmp(argv[i], "tu=", 3))
      TU = g_ascii_strtoull(argv[i] + 3, NULL, 0);
    else if (!strncmp(argv[i], "tr=", 3))
      TR = g_ascii_strtoull(argv[i] + 3, NULL, 0);
    else if (!strncmp(argv[i], "watch=", 6))
      watch_address = g_ascii_strtoull(argv[i] + 6, NULL, 0);
    else if (!strncmp(argv[i], "watchpc=", 8))
      watch_pc = g_ascii_strtoull(argv[i] + 8, NULL, 0);
  }
  if (!TU || !TR)
    return -1;
  inflight_by_tcx =
      g_hash_table_new_full(g_direct_hash, g_direct_equal, NULL, g_free);
  fd_stats = g_hash_table_new_full(g_direct_hash, g_direct_equal, NULL, g_free);
  mount_events = g_ptr_array_new_with_free_func(g_free);
  fs_events = g_ptr_array_new_with_free_func(g_free);
  error_events = g_ptr_array_new_with_free_func(g_free);
  syscall_timeline = g_ptr_array_new_with_free_func(g_free);
  qemu_plugin_register_vcpu_init_cb(id, vcpu_init);
  qemu_plugin_register_vcpu_tb_trans_cb(id, block_translate);
  qemu_plugin_register_atexit_cb(id, plugin_exit, NULL);
  return 0;
}
