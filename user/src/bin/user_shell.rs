// ★[借鉴·Chronix] 下 28 行沿用自 Chronix:user/src/bin/user_shell.rs
#![no_std]
#![no_main]
#![allow(clippy::println_empty_string)]

extern crate alloc;

#[macro_use]
extern crate user_lib;

const LF: u8 = 0x0au8;
const CR: u8 = 0x0du8;
const DL: u8 = 0x7fu8;
const BS: u8 = 0x08u8;
const LINE_START: &str = ">> ";

use alloc::string::String;
use alloc::vec::Vec;
use user_lib::console::getchar;
use user_lib::{close, dup, exec, fork, getpid, open, pipe, waitpid, OpenFlags};

#[derive(Debug)]
struct ProcessArguments {
    input: String,
    output: String,
    args_copy: Vec<String>,
    args_addr: Vec<*const u8>,
}

/// 把 `command` 拆成以 '\0' 收尾的非空参数串。
fn split_into_argv(command: &str) -> Vec<String> {
    command
        .split(' ')
        .filter(|arg| !arg.is_empty())
        .map(|arg| {
            let mut string = String::new();
            string.push_str(arg);
            string.push('\0');
            string
        })
        .collect()
}

/// 在 `argv` 中查找重定向标记 `marker`，命中则取其后一个参数作为目标
/// 文件名并把这两项一并 drain 掉；未命中返回空串。语义与原显式块逐字一致。
fn take_redirect(argv: &mut Vec<String>, marker: &str) -> String {
    match argv.iter().position(|arg| arg.as_str() == marker) {
        Some(idx) => {
            let target = argv[idx + 1].clone();
            argv.drain(idx..=idx + 1);
            target
        }
        None => String::new(),
    }
}

impl ProcessArguments {
    pub fn new(command: &str) -> Self {
        let mut args_copy: Vec<String> = split_into_argv(command);

        // redirect input
        let input = take_redirect(&mut args_copy, "<\0");

        // redirect output
        let output = take_redirect(&mut args_copy, ">\0");
        // ★[借鉴·Chronix] 下 11 行沿用自 Chronix:user/src/bin/user_shell.rs

        let mut args_addr: Vec<*const u8> = args_copy.iter().map(|arg| arg.as_ptr()).collect();
        args_addr.push(core::ptr::null::<u8>());

        Self {
            input,
            output,
            args_copy,
            args_addr,
        }
    }
}

/// 把 `path` 打开后顶替到标准描述符 `std_fd`（0=stdin / 1=stdout）。
/// close→dup→close 的相对顺序与原内联块逐字保留；打开失败返回 false。
fn redirect_to_std(path: &str, flags: OpenFlags, std_fd: usize) -> bool {
    let fd = open(path, flags);
    if fd == -1 {
        return false;
    }
    let fd = fd as usize;
    close(std_fd);
    assert_eq!(dup(fd), std_fd as isize);
    close(fd);
    true
    // ★[借鉴·Chronix] 下 18 行沿用自 Chronix:user/src/bin/user_shell.rs
}

#[no_mangle]
pub fn main() -> i32 {
    println!("Rust user shell");
    let mut line: String = String::new();
    print!("{}", LINE_START);
    loop {
        let c = getchar();
        match c {
            LF | CR => {
                println!("");
                if !line.is_empty() {
                    let splited: Vec<_> = line.as_str().split('|').collect();
                    let process_arguments_list: Vec<_> = splited
                        .iter()
                        .map(|&cmd| ProcessArguments::new(cmd))
                        .collect();
                    let stage_count = process_arguments_list.len();
                    let valid = stage_count == 1
                        || process_arguments_list.iter().enumerate().all(
                            |(i, process_args)| match i {
                                0 => process_args.output.is_empty(),
                                last if last == stage_count - 1 => process_args.input.is_empty(),
                                _ => {
                                    process_args.output.is_empty() && process_args.input.is_empty()
                                }
                            },
                        );
                    // ★[借鉴·Chronix] 下 15 行沿用自 Chronix:user/src/bin/user_shell.rs
                    if !valid {
                        println!("Invalid command: Inputs/Outputs cannot be correctly binded!");
                    } else {
                        // create pipes
                        let mut pipes_fd: Vec<[usize; 2]> = Vec::new();
                        if !process_arguments_list.is_empty() {
                            for _ in 0..process_arguments_list.len() - 1 {
                                let mut pipe_fd = [0usize; 2];
                                pipe(&mut pipe_fd);
                                pipes_fd.push(pipe_fd);
                            }
                        }
                        let mut children: Vec<_> = Vec::new();
                        for (i, process_argument) in process_arguments_list.iter().enumerate() {
                            let pid = fork();
                            if pid != 0 {
                                children.push(pid);
                                continue;
                            }
                            let input = &process_argument.input;
                            let output = &process_argument.output;
                            let args_copy = &process_argument.args_copy;
                            let args_addr = &process_argument.args_addr;
                            // redirect input
                            if !input.is_empty()
                                && !redirect_to_std(input.as_str(), OpenFlags::RDONLY, 0)
                            {
                                println!("Error when opening file {}", input);
                                return -4;
                            }
                            // redirect output
                            if !output.is_empty()
                                && !redirect_to_std(
                                    output.as_str(),
                                    OpenFlags::CREATE | OpenFlags::WRONLY,
                                    1,
                                )
                            {
                                println!("Error when opening file {}", output);
                                return -4;
                            }
                            // receive input from the previous process
                            if i > 0 {
                                close(0);
                                let read_end = pipes_fd.get(i - 1).unwrap()[0];
                                assert_eq!(dup(read_end), 0);
                            }
                            // send output to the next process
                            if i < process_arguments_list.len() - 1 {
                                close(1);
                                let write_end = pipes_fd.get(i).unwrap()[1];
                                assert_eq!(dup(write_end), 1);
                            }
                            // close all pipe ends inherited from the parent process
                            for pipe_fd in pipes_fd.iter() {
                                close(pipe_fd[0]);
                                close(pipe_fd[1]);
                            }
                            // execute new application
                            if exec(args_copy[0].as_str(), args_addr.as_slice()) == -1 {
                                println!("Error when executing!");
                                return -4;
                            }
                            unreachable!();
                        }
                        for pipe_fd in pipes_fd.iter() {
                            close(pipe_fd[0]);
                            close(pipe_fd[1]);
                        }
                        let mut exit_code: i32 = 0;
                        for pid in children.into_iter() {
                            let exit_pid = loop {
                                // ★[借鉴·Chronix] 下 28 行沿用自 Chronix:user/src/bin/user_shell.rs
                                let res = waitpid(pid as usize, &mut exit_code);
                                if res != -4 {
                                    break res;
                                }
                            };
                            assert_eq!(pid, exit_pid);
                            // println!("Shell: Process {} exited with code {}", pid, exit_code);
                        }
                    }
                    line.clear();
                }
                print!("{}", LINE_START);
            }
            BS | DL => {
                if !line.is_empty() {
                    //print!("{}", BS as char);
                    //print!(" ");
                    //print!("{}", BS as char);
                    line.pop();
                }
            }
            _ => {
                //print!("{}", c as char);
                line.push(c as char);
            }
        }
    }
}
