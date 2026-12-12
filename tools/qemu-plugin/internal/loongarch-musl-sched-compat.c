/* SPDX-License-Identifier: MIT */
/*
 * The historical LoongArch musl toolchain in the P02 payload exports
 * sched_getparam() and sched_getscheduler() as fixed ENOSYS stubs even
 * though the generic LoongArch syscall ABI defines all three operations.
 *
 * Keep this compatibility layer payload-local instead of replacing libc:
 * RV64's musl implements these calls correctly, and changing the shared
 * libc would unnecessarily widen the regression surface for every tool.
 */
#define _GNU_SOURCE
#include <sched.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <unistd.h>

int sched_getparam(pid_t pid, struct sched_param *param)
{
	return (int)syscall(SYS_sched_getparam, pid, param);
}

int sched_getscheduler(pid_t pid)
{
	return (int)syscall(SYS_sched_getscheduler, pid);
}

int sched_setscheduler(pid_t pid, int policy,
		       const struct sched_param *param)
{
	return (int)syscall(SYS_sched_setscheduler, pid, policy, param);
}
