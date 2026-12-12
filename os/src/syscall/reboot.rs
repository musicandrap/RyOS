use core::time::Duration;

#[cfg(feature = "cagentdiag")]
use hal::instruction::InstructionHal;
use hal::println;

use crate::{
    executor::os_send_shutdown,
    signal::{SigInfo, SIGTERM},
    task::{current_task, manager::TASK_MANAGER, INITPROC_PID},
    timer::timed_task::suspend_timeout,
};

use super::SysError;

pub async fn sys_reboot(
    _magic1: i32,
    _magic2: i32,
    _cmd: u32,
    _arg: usize,
) -> Result<isize, SysError> {
    #[cfg(feature = "cagentdiag")]
    {
        let tid = current_task().map_or(0, |task| task.tid());
        println!(
            "[CAGENTDIAG reboot-enter] tid={} cpu={} magic1={:#x} magic2={:#x} cmd={:#x} arg={:#x}",
            tid,
            hal::instruction::Instruction::get_tp(),
            _magic1,
            _magic2,
            _cmd,
            _arg,
        );
    }
    os_send_shutdown();
    #[cfg(feature = "cagentdiag")]
    println!(
        "[CAGENTDIAG reboot-published] cpu={}",
        hal::instruction::Instruction::get_tp(),
    );
    Ok(0)
}
