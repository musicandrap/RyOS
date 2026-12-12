// ★[借鉴·Chronix] 下 15 行沿用自 Chronix:user/src/bin/virtnet.rs
#![no_std]
#![no_main]

const AF_INET: u16 = 2;
const SOCK_STREAM: u16 = 1;
const IP_ADDR: u32 = 0x0a00020f; // 10.0.2.15 的网络字节序
const PORT: u16 = 0x15b3; // 5555 端口的网络字节序

extern crate user_lib;

use core::panic;

use user_lib::*;

/// 关闭一组 fd 后以 `code` 退出(收尾路径表驱动,统一一处)。
fn shutdown(fds: &[usize], code: i32) -> ! {
    let mut idx = 0;
    while idx < fds.len() {
        close(fds[idx]);
        idx += 1;
    }
    exit(code)
}

/// 构造一个 (ip, port) 的 SockaddrIn 并回报其字节长度。
fn endpoint(ip: u32, port: u16) -> (SockaddrIn, u32) {
    let addr = SockaddrIn::new(ip, port);
    let span = core::mem::size_of_val(&addr) as u32;
    (addr, span)
}

/// 校验系统调用结果 `got` 恰为期望值 `want`,否则关闭 `fds` 并退出 1。
fn expect_len(got: isize, want: isize, fds: &[usize]) {
    if got != want {
        shutdown(fds, 1);
    }
}

/// 校验 `got` 非负,否则关闭 `fds` 并退出 1,成功时把它窄化为 fd。
fn expect_ok(got: isize, fds: &[usize]) -> isize {
    match got.is_negative() {
        false => got,
        true => shutdown(fds, 1),
    }
}

#[no_mangle]
fn main() -> ! {
    // 创建服务器套接字
    let sockfd = match socket(AF_INET as i32, SOCK_STREAM.into(), 0) {
        fd if fd >= 0 => fd,
        _ => unsafe { exit(1) },
    };
    println!("[SERVER] Socket created (fd = {})", sockfd);
    // 绑定地址和端口
    let (server_addr, addr_span) = endpoint(IP_ADDR, PORT);
    let bound = unsafe {
        bind(
            sockfd as usize,
            &server_addr as *const SockaddrIn,
            addr_span,
        )
    };
    expect_ok(bound, &[sockfd as usize]);
    println!("[SERVER] Bound to port {}", PORT);
    // 开始监听
    expect_ok(listen(sockfd as usize, 5), &[sockfd as usize]);
    println!("[SERVER] Listening on port {}...", PORT);
    // 创建子进程
    let pid = fork();
    match pid {
        p if p < 0 => shutdown(&[sockfd as usize], 1),
        // 子进程作为客户端
        0 => client_process(),
        // 父进程作为服务器
        _ => server_process(sockfd as i32, pid as i32),
    }
}

fn client_process() -> ! {
    // 创建客户端套接字
    let sockfd = match socket(AF_INET as i32, SOCK_STREAM as i32, 0) {
        fd if fd >= 0 => fd,
        _ => exit(1),
    };
    println!("[CLIENT] Socket created (fd = {})", sockfd);
    // 连接服务器
    let (server_addr, addr_span) = endpoint(IP_ADDR, PORT);
    let guard = [sockfd as usize];
    expect_ok(
        connect(
            sockfd as usize,
            &server_addr as *const SockaddrIn,
            addr_span,
        ),
        &guard,
    );
    println!("[CLIENT] Connected to server");
    // 测试数据
    let data = b"test";
    let want = data.len() as isize;

    // 发送数据
    expect_len(write(sockfd as usize, data, data.len()), want, &guard);
    println!("[CLIENT] Sent data to server");
    // 接收响应
    let mut buf = [0u8; 4];
    expect_len(read(sockfd as usize, &mut buf), want, &guard);
    println!(
        "[CLIENT] Received data from server: {}",
        core::str::from_utf8(&buf).unwrap()
    );
    // 验证数据
    if &buf != data {
        shutdown(&guard, 1);
    }

    shutdown(&guard, 0)
}

fn server_process(sockfd: i32, pid: i32) -> ! {
    // 接受客户端连接
    let (mut client_addr, mut addr_len) = endpoint(0, 0);
    let client_sockfd = expect_ok(
        accept(
            sockfd as usize,
            &mut client_addr as *mut SockaddrIn,
            &mut addr_len as *mut u32,
        ),
        &[sockfd as usize],
    );
    println!(
        "[SERVER] Accepted connection from client (fd = {})",
        client_sockfd
    );

    // 处理数据
    let mut buf = [0u8; 4];
    let len = buf.len() as isize;
    let guard = [client_sockfd as usize, sockfd as usize];
    expect_len(read(client_sockfd as usize, &mut buf), len, &guard);
    println!(
        "[SERVER] Received data from client: {}",
        core::str::from_utf8(&buf).unwrap()
    );

    // 回显数据
    expect_len(
        write(client_sockfd as usize, &mut buf, len as usize),
        len,
        &guard,
    );

    // 清理资源
    close(client_sockfd as usize);
    close(sockfd as usize);

    // 等待子进程退出
    let mut status = 0;
    if waitpid(pid as usize, &mut status).is_negative() {
        exit(1);
    }

    // 检查子进程状态
    match status {
        0 => exit(0),
        _ => exit(1),
    }
}
