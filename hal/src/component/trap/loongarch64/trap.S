.altmacro

.equ CRMD,  0x0
.equ PRMD,  0x1
.equ ESTAT, 0x5
.equ ERA,   0x6
.equ BADV,  0x7
.equ BADI,  0x8
.equ KSAVE_CTX,  0x30
.equ KSAVE_T0, 0x31
.equ KSAVE_T1, 0x32
.equ KSAVE_STACK_LOW, 0x33
.equ KSAVE_STACK_HIGH, 0x34
.equ KSAVE_EMERG_TOP, 0x35
.equ KSAVE_FAULT_SP, 0x36
.equ KSAVE_STATE, 0x37
.equ KERNEL_TRAP_FRAME_SIZE, 24*8
.equ EMERGENCY_TRAP_FRAME_SIZE, 16*8

.equ FATAL_BAD_STACK_ALIGN, 1
.equ FATAL_BAD_STACK_RANGE, 2
.equ FATAL_PROLOGUE_REENTRY, 3
.equ FATAL_BAD_USER_KERNEL_SP, 4
.equ FATAL_RESTORE_REENTRY, 5
.equ FATAL_BAD_PREVIOUS_PLV, 6
.equ FATAL_BAD_USER_PRMD, 7

.macro SAVE_GP n
    st.d $r\n, $sp, \n*8
.endm
.macro LOAD_GP n
    ld.d $r\n, $sp, \n*8
.endm
    .section .text
    .globl __trap_common
    .globl __trap_common_end
    .globl __trap_from_user
    .globl __trap_from_user_context_ready
    .globl __trap_from_user_end
    .globl __restore
    .globl __restore_context_ready
    .globl __restore_end
    .globl __trap_from_kernel
    .globl __trap_from_kernel_csrs_ready
    .globl __trap_from_kernel_frame_ready
    .globl __trap_from_kernel_end
    .globl __trap_emergency_entry
    .globl __trap_double_fatal
    .globl __user_rw_exception_entry
    .globl __user_rw_estat_ready
    .globl __user_rw_return
    .globl __user_rw_exception_end
    .globl __user_rw_trap_vector
    .align 12
/*
 * EENTRY permanently points here.  On every ordinary exception PRMD.PPLV
 * records the privilege level that was interrupted: PLV0 is a kernel trap,
 * while userspace runs at PLV3.  Save t0 in a second per-CPU kernel scratch
 * CSR before inspecting PRMD, then restore it before entering either existing
 * save path.  Hardware has already cleared CRMD.IE at this point, so an
 * ordinary timer/IPI cannot nest inside this routing window.
 *
 * KSAVE_CTX remains exclusively owned by the user-stack/TrapContext exchange;
 * sharing it with the router would destroy the TrapContext pointer installed
 * by __restore.
 */
__trap_common:
    csrwr $t0, KSAVE_T0
    csrrd $t0, PRMD
    andi  $t0, $t0, 0x3
    beqz  $t0, 1f
    addi.d $t0, $t0, -3
    beqz  $t0, 2f
    csrrd $t0, KSAVE_T0
    b     __trap_bad_previous_plv
1:
    csrrd $t0, KSAVE_T0
    b     __trap_from_kernel
2:
    csrrd $t0, KSAVE_T0
    b     __trap_from_user
__trap_common_end:

__trap_from_user:
    csrwr $sp, KSAVE_CTX
    # now sp->*TrapContext in user space, KSAVE_CTX->user stack
    # Mark the no-fault save window before its first memory access.  If the
    # internal TrapContext pointer is corrupt, the resulting PLV0 exception
    # observes STATE=1 and switches to the emergency stack exactly once.
    csrwr $t0, KSAVE_T0
    csrrd $t0, KSAVE_STATE
    bnez  $t0, __trap_from_user_busy
    ori   $t0, $zero, 1
    csrwr $t0, KSAVE_STATE
    csrrd $t0, KSAVE_T0
__trap_from_user_context_ready:

    # save ra
    st.d $r1, $sp, 1*8
    # save tp
    st.d $r2, $sp, 2*8

    # skip sp(r3), we will save it later

    # save r4~r31
    .set n, 4
    .rept 28
        SAVE_GP %n
        .set n, n+1
    .endr

    # we can use t0/t1/t2 freely, because they have been saved in TrapContext
    csrrd $t0, PRMD
    csrrd $t1, ERA
    st.d $t0, $sp, 32*8
    st.d $t1, $sp, 33*8
    # read user stack from KSAVE_CTX and save it in TrapContext
    csrrd $t2, KSAVE_CTX
    st.d $t2, $sp, 3*8

    # move to kernel_sp
    # Load callee-saved registers (s0-s11)
    ld.d $ra, $sp, 35*8
    ld.d $s0, $sp, 36*8
    ld.d $s1, $sp, 37*8
    ld.d $s2, $sp, 38*8
    ld.d $s3, $sp, 39*8
    ld.d $s4, $sp, 40*8
    ld.d $s5, $sp, 41*8
    ld.d $s6, $sp, 42*8
    ld.d $s7, $sp, 43*8
    ld.d $s8, $sp, 44*8
    ld.d $fp, $sp, 45*8
    ld.d $tp, $sp, 46*8

    # Validate the saved per-CPU kernel SP before making it live.  `$tp` still
    # belongs to userspace here, so all bounds come from CPU-local KSave CSRs.
    ld.d $t0, $sp, 34*8
    csrwr $t1, KSAVE_T1
    andi  $t1, $t0, 0xf
    bnez  $t1, __trap_bad_user_kernel_sp
    csrrd $t1, KSAVE_STACK_LOW
    addi.d $t1, $t1, KERNEL_TRAP_FRAME_SIZE
    bltu  $t0, $t1, __trap_bad_user_kernel_sp
    csrrd $t1, KSAVE_STACK_HIGH
    bltu  $t1, $t0, __trap_bad_user_kernel_sp
    move  $sp, $t0
    csrwr $zero, KSAVE_STATE
    # jump to trap_handler
    ret
__trap_from_user_end:

__trap_from_user_busy:
    csrwr $t1, KSAVE_T1
    ori   $t1, $zero, FATAL_PROLOGUE_REENTRY
    b     __trap_emergency_entry

__trap_bad_user_kernel_sp:
    ori   $t1, $zero, FATAL_BAD_USER_KERNEL_SP
    b     __trap_emergency_entry

__restore:
    # a0: *TrapContext in user space(Constant); a1: user space token
    csrwr $a0, KSAVE_CTX
    # csrwr will exchange $a0 and KSAVE_CTX, need to read back
    csrrd $a0, KSAVE_CTX
    # TrapContext is an internal kernel object.  A fault while writing/loading
    # it is not recoverable through the ordinary page-fault path.
    csrwr $t0, KSAVE_T0
    csrwr $t1, KSAVE_T1
    csrrd $t0, KSAVE_STATE
    bnez  $t0, __restore_busy
    ori   $t0, $zero, 1
    csrwr $t0, KSAVE_STATE
    csrrd $t0, KSAVE_T0
    csrrd $t1, KSAVE_T1
__restore_context_ready:
    # save kernel callee-saved regs
    st.d $sp, $a0, 34*8
    st.d $ra, $a0, 35*8
    st.d $s0, $a0, 36*8
    st.d $s1, $a0, 37*8
    st.d $s2, $a0, 38*8
    st.d $s3, $a0, 39*8
    st.d $s4, $a0, 40*8
    st.d $s5, $a0, 41*8
    st.d $s6, $a0, 42*8
    st.d $s7, $a0, 43*8
    st.d $s8, $a0, 44*8
    st.d $fp, $a0, 45*8
    st.d $tp, $a0, 46*8
    move $sp, $a0

    # restore prmd/era
    ld.d $t0, $sp, 32*8
    ld.d $t1, $sp, 33*8
    # A user TrapContext must always return to PLV3.  Checking this before
    # publishing PRMD prevents a corrupt or racy context initializer from
    # executing userspace at PLV0; that failure would otherwise surface only
    # on a later interrupt with a userspace SP and obscure the real cause.
    # PPLV=3 and PIE=1 are mandatory.  PWE may be set only by the kernel's
    # PTRACE_SINGLESTEP arm path; user register and signal ABIs do not expose
    # PRMD, and every cancellation path clears it before the context resumes.
    # Checking the architectural privilege/interrupt bits still prevents a
    # corrupt context from returning to PLV0 or with preemption disabled.
    andi  $t2, $t0, 0x7
    addi.d $t2, $t2, -7
    bnez  $t2, __restore_bad_user_prmd
    csrwr $t0, PRMD
    csrwr $t1, ERA

    # restore general purpose registers except x0/sp/tp
    # load ra
    ld.d $r1, $sp, 1*8
    # load tp
    ld.d $r2, $sp, 2*8

    # load r4~r31
    .set n, 4
    .rept 28
        LOAD_GP %n
        .set n, n+1
    .endr

    # back to user stack
    ld.d $sp, $sp, 3*8
    csrwr $zero, KSAVE_STATE
    ertn
__restore_end:

__restore_busy:
    ori   $t1, $zero, FATAL_RESTORE_REENTRY
    b     __trap_emergency_entry

__restore_bad_user_prmd:
    ori   $t1, $zero, FATAL_BAD_USER_PRMD
    b     __trap_emergency_entry

__trap_from_kernel:
    # This label is also reached directly from the temporary user-access
    # vector, so it must spill its own scratch registers instead of relying on
    # __trap_common.
    csrwr $t0, KSAVE_T0
    csrwr $t1, KSAVE_T1
    csrrd $t0, KSAVE_STATE
    bnez  $t0, __trap_kernel_prologue_busy

    # Validate before the first memory access.  Requiring one complete frame
    # above LOW avoids unsigned underflow in the reserve step.
    andi  $t0, $sp, 0xf
    bnez  $t0, __trap_bad_stack_align
    csrrd $t0, KSAVE_STACK_LOW
    addi.d $t0, $t0, KERNEL_TRAP_FRAME_SIZE
    bltu  $sp, $t0, __trap_bad_stack_range
    csrrd $t0, KSAVE_STACK_HIGH
    bltu  $t0, $sp, __trap_bad_stack_range

    # STATE=1 closes the remaining hole where a store can fault despite valid
    # numeric bounds.  A recursive entry will switch to emergency, not reserve
    # another frame on the same bad stack.
    ori   $t0, $zero, 1
    csrwr $t0, KSAVE_STATE
    addi.d $sp, $sp, -KERNEL_TRAP_FRAME_SIZE

    # need to save caller-saved regs
    csrrd $t0, PRMD
    csrrd $t1, ERA
__trap_from_kernel_csrs_ready:
    st.d $t0, $sp, 1*8
    st.d $t1, $sp, 2*8
    st.d $r21, $sp, 3*8
    st.d $tp, $sp, 4*8
    st.d $a0, $sp, 5*8
    st.d $a1, $sp, 6*8
    st.d $a2, $sp, 7*8
    st.d $a3, $sp, 8*8
    st.d $a4, $sp, 9*8
    st.d $a5, $sp, 10*8
    st.d $a6, $sp, 11*8
    st.d $a7, $sp, 12*8
    csrrd $t0, KSAVE_T0
    csrrd $t1, KSAVE_T1
    st.d $t0, $sp, 13*8
    st.d $t1, $sp, 14*8
    st.d $t2, $sp, 15*8
    st.d $t3, $sp, 16*8
    st.d $t4, $sp, 17*8
    st.d $t5, $sp, 18*8
    st.d $t6, $sp, 19*8
    st.d $t7, $sp, 20*8
    st.d $t8, $sp, 21*8
    # save fp for backtrace
    st.d $fp, $sp, 22*8
    st.d $ra, $sp, 23*8
    addi.d $fp, $sp, KERNEL_TRAP_FRAME_SIZE
    csrwr $zero, KSAVE_STATE
__trap_from_kernel_frame_ready:
    bl kernel_trap_handler
    ld.d $t0, $sp, 1*8
    ld.d $t1, $sp, 2*8
    csrwr $t0, PRMD
    csrwr $t1, ERA
    ld.d $r21, $sp, 3*8
    ld.d $tp, $sp, 4*8
    ld.d $a0, $sp, 5*8
    ld.d $a1, $sp, 6*8
    ld.d $a2, $sp, 7*8
    ld.d $a3, $sp, 8*8
    ld.d $a4, $sp, 9*8
    ld.d $a5, $sp, 10*8
    ld.d $a6, $sp, 11*8
    ld.d $a7, $sp, 12*8
    ld.d $t0, $sp, 13*8
    ld.d $t1, $sp, 14*8
    ld.d $t2, $sp, 15*8
    ld.d $t3, $sp, 16*8
    ld.d $t4, $sp, 17*8
    ld.d $t5, $sp, 18*8
    ld.d $t6, $sp, 19*8
    ld.d $t7, $sp, 20*8
    ld.d $t8, $sp, 21*8
    ld.d $fp, $sp, 22*8
    ld.d $ra, $sp, 23*8
    addi.d $sp, $sp, 24*8
    ertn
__trap_from_kernel_end:

__trap_kernel_prologue_busy:
    ori   $t1, $zero, FATAL_PROLOGUE_REENTRY
    b     __trap_emergency_entry

__trap_bad_stack_align:
    ori   $t1, $zero, FATAL_BAD_STACK_ALIGN
    b     __trap_emergency_entry

__trap_bad_stack_range:
    ori   $t1, $zero, FATAL_BAD_STACK_RANGE
    b     __trap_emergency_entry

__trap_bad_previous_plv:
    csrwr $t0, KSAVE_T0
    csrwr $t1, KSAVE_T1
    ori   $t1, $zero, FATAL_BAD_PREVIOUS_PLV

/*
 * t1 carries the fatal reason; original t0/t1 are already in their KSave
 * slots.  STATE=2 makes any further synchronous exception take the no-stack
 * double-fatal path.  KSAVE_FAULT_SP captures the suspect pointer while
 * csrrd-to-sp switches stacks without needing a CPU id or userspace `$tp`.
 */
__trap_emergency_entry:
    csrrd $t0, KSAVE_STATE
    addi.d $t2, $t0, -2
    beqz  $t2, __trap_double_fatal
    move  $t2, $t0
    ori   $t0, $zero, 2
    csrwr $t0, KSAVE_STATE
    csrwr $sp, KSAVE_FAULT_SP
    csrrd $sp, KSAVE_EMERG_TOP
    beqz  $sp, __trap_double_fatal
    andi  $t0, $sp, 0xf
    bnez  $t0, __trap_double_fatal
    addi.d $sp, $sp, -EMERGENCY_TRAP_FRAME_SIZE

    st.d  $t1, $sp, 0*8
    st.d  $t2, $sp, 1*8
    csrrd $t0, KSAVE_FAULT_SP
    st.d  $t0, $sp, 2*8
    csrrd $t0, KSAVE_STACK_LOW
    st.d  $t0, $sp, 3*8
    csrrd $t0, KSAVE_STACK_HIGH
    st.d  $t0, $sp, 4*8
    csrrd $t0, ERA
    st.d  $t0, $sp, 5*8
    csrrd $t0, BADV
    st.d  $t0, $sp, 6*8
    csrrd $t0, BADI
    st.d  $t0, $sp, 7*8
    csrrd $t0, ESTAT
    st.d  $t0, $sp, 8*8
    csrrd $t0, PRMD
    st.d  $t0, $sp, 9*8
    st.d  $ra, $sp, 10*8
    st.d  $fp, $sp, 11*8
    st.d  $tp, $sp, 12*8
    csrrd $t0, KSAVE_T0
    st.d  $t0, $sp, 13*8
    csrrd $t0, KSAVE_T1
    st.d  $t0, $sp, 14*8
    csrrd $t0, 0x20
    st.d  $t0, $sp, 15*8
    move  $a0, $sp
    bl    __la_trap_stack_fatal

/*
 * STATE=2 recursion cannot trust any memory, including the emergency stack.
 * The QEMU virt poweroff register is in the boot-installed uncached DMW.
 */
__trap_double_fatal:
    li.d  $t0, 0x80000000100e001c
    ori   $t1, $zero, 0x34
    st.b  $t1, $t0, 0
1:
    b     1b


__user_rw_exception_entry:
    csrrd   $a0, ERA
    addi.d  $a0, $a0, 4
    csrwr   $a0, ERA
    csrrd   $a1, ESTAT
    srli.d  $a1, $a1, 16
    andi    $a1, $a1, 0x3f
__user_rw_estat_ready:
    move    $a0, $zero
__user_rw_return:
    ertn
__user_rw_exception_end:

# 在计算中断的例外入口时，中断对应的例外号是中断号+64
    .align 12
__user_rw_trap_vector:
    nop
    nop
    b __user_rw_exception_entry
    nop
    b __user_rw_exception_entry
    nop
    b __trap_from_kernel
    nop
    b __user_rw_exception_entry
    nop
    .rept 123
        b __trap_from_kernel
        nop
    .endr
