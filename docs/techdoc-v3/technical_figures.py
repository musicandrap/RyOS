"""Compact paper-style figures for the RyOS technical document.

All figures are drawn with Pillow so the build remains self-contained.
"""

from __future__ import annotations

from pathlib import Path
import math

from PIL import Image, ImageDraw, ImageFont


INK = "#111111"
GRAY = "#666666"
LIGHT = "#F1F1EF"
MID = "#B8B8B3"
RED = "#A83434"
WHITE = "#FFFFFF"
FONT = "/Users/chen/Library/Fonts/NotoSansCJKsc-Medium.otf"
SERIF = "/Users/chen/Library/Fonts/NotoSerifCJKsc-Medium.otf"

CAPTIONS = {
    "source_scale": "当前内核源码规模与主要模块分布",
    "architecture_schematic": "内核分层、接口边界与依赖方向",
    "boot_multicore": "BSP 与 AP 的发布—观察启动协议",
    "executor_queues": "每核执行器、就绪队列和定向唤醒",
    "task_lifecycle": "进程、线程组与任务回收状态",
    "ipc_wait_graph": "事件对象、等待者登记和锁外唤醒",
    "signal_frame_layout": "用户信号帧与备用栈布局",
    "address_space_layout": "VMA、页表和物理页之间的关系",
    "page_lifecycle": "物理页从准备、发布到回收的生命周期",
    "tlb_shootdown": "PTE 发布、mailbox、失效与 ACK 顺序",
    "pagecache_singleflight": "页缓存 single-flight 的 leader/follower 状态机",
    "virtio_descriptor_flow": "VirtIO descriptor、avail 与 used 所有权转移",
    "network_poll_path": "从设备中断到套接字 Waker 的网络处理路径",
    "trap_dispatch": "陷入入口、原因分类与返回路径",
    "ipi_mailbox": "IPI 边沿通知与权威 mailbox 的职责分离",
    "negative_tlb_pair": "LoongArch64 负 TLB 双页项的原位发布与回退",
    "analysis_loop": "静默运行、内核探针与 QEMU 插件的闭环分析",
    "signal_fast_path": "SignalIntrFut 从固定扫描到可执行信号快路",
    "thp_negative_ab": "THP 候选在相同进度边界的负向 A/B",
    "performance_times": "双架构 BuildStorm 正式构建时间与官方 Linux 基线",
    "instruction_reduction": "关键内核路径的动态工作量下降",
    "validation_ladder": "从编译到完整链路的分层验证",
}


def _font(size: int, serif=False):
    return ImageFont.truetype(SERIF if serif else FONT, size)


def _canvas(w=2400, h=950):
    return Image.new("RGB", (w, h), WHITE)


def _text(draw, xy, text, size=36, fill=INK, anchor="mm", serif=False,
          align="center", spacing=8):
    draw.multiline_text(xy, text, font=_font(size, serif), fill=fill,
                        anchor=anchor, align=align, spacing=spacing)


def _box(draw, xy, text, fill=WHITE, outline=INK, width=3, dashed=False,
         size=34):
    x1, y1, x2, y2 = xy
    if dashed:
        dash = 18
        gap = 12
        for x in range(x1, x2, dash + gap):
            draw.line((x, y1, min(x + dash, x2), y1), fill=outline, width=width)
            draw.line((x, y2, min(x + dash, x2), y2), fill=outline, width=width)
        for y in range(y1, y2, dash + gap):
            draw.line((x1, y, x1, min(y + dash, y2)), fill=outline, width=width)
            draw.line((x2, y, x2, min(y + dash, y2)), fill=outline, width=width)
    else:
        draw.rectangle(xy, fill=fill, outline=outline, width=width)
    _text(draw, ((x1 + x2) // 2, (y1 + y2) // 2), text, size=size)


def _arrowhead(draw, a, b, fill=INK, size=18):
    x1, y1 = a
    x2, y2 = b
    ang = math.atan2(y2 - y1, x2 - x1)
    pts = [(x2, y2)]
    for off in (2.68, -2.68):
        pts.append((x2 + size * math.cos(ang + off),
                    y2 + size * math.sin(ang + off)))
    draw.polygon(pts, fill=fill)


def _arrow(draw, a, b, fill=INK, width=4, dashed=False):
    _segment(draw, a, b, fill=fill, width=width, dashed=dashed)
    _arrowhead(draw, a, b, fill=fill)


def _segment(draw, a, b, fill=INK, width=4, dashed=False):
    """Draw a connector segment without an arrowhead."""
    x1, y1 = a
    x2, y2 = b
    if not dashed:
        draw.line((x1, y1, x2, y2), fill=fill, width=width)
        return
    steps = 18
    for i in range(0, steps, 2):
        t1, t2 = i / steps, min((i + 1) / steps, 1)
        draw.line((x1 + (x2 - x1) * t1, y1 + (y2 - y1) * t1,
                   x1 + (x2 - x1) * t2, y1 + (y2 - y1) * t2),
                  fill=fill, width=width)


def _rounded_polyline(points, radius=18):
    """Return a sampled polyline with compact rounded orthogonal corners."""
    if len(points) < 3:
        return list(points)
    result = [points[0]]
    for previous, corner, following in zip(points, points[1:-1], points[2:]):
        in_dx, in_dy = corner[0] - previous[0], corner[1] - previous[1]
        out_dx, out_dy = following[0] - corner[0], following[1] - corner[1]
        in_len = math.hypot(in_dx, in_dy)
        out_len = math.hypot(out_dx, out_dy)
        if in_len == 0 or out_len == 0:
            result.append(corner)
            continue
        r = min(radius, in_len / 3, out_len / 3)
        before = (corner[0] - in_dx / in_len * r,
                  corner[1] - in_dy / in_len * r)
        after = (corner[0] + out_dx / out_len * r,
                 corner[1] + out_dy / out_len * r)
        result.append(before)
        for step in range(1, 6):
            t = step / 5
            omt = 1 - t
            result.append((
                omt * omt * before[0] + 2 * omt * t * corner[0] + t * t * after[0],
                omt * omt * before[1] + 2 * omt * t * corner[1] + t * t * after[1],
            ))
    result.append(points[-1])
    return result


def _poly_arrow(draw, points, fill=INK, width=4, dashed=False):
    """Draw an orthogonal connector whose final segment carries the arrowhead."""
    if len(points) < 2:
        return
    if dashed:
        for start, end in zip(points[:-1], points[1:]):
            _segment(draw, start, end, fill=fill, width=width, dashed=True)
    else:
        draw.line(_rounded_polyline(points), fill=fill, width=width, joint="curve")
    _arrowhead(draw, points[-2], points[-1], fill=fill)


def _note(draw, text, y=895, fill=GRAY):
    _text(draw, (1200, y), text, 29, fill=fill)


def _save(img, out: Path, name: str):
    img.save(out / f"{name}.png", dpi=(300, 300))


def architecture(out):
    img = _canvas(h=1050)
    d = ImageDraw.Draw(img)
    row_defs = [
        (70, 215, "用户态", ["glibc 程序", "动态加载器", "构建工具", "网络程序"]),
        (275, 420, "Linux ABI", ["系统调用", "进程 / 信号", "文件描述符", "套接字接口"]),
        (480, 625, "内核机制", ["异步执行器", "虚拟内存", "VFS / 页缓存", "网络协议栈"]),
        (685, 830, "架构与设备", ["RISC-V HAL", "LoongArch HAL", "VirtIO", "中断 / 时间"]),
    ]
    x0, gap, w = 300, 34, 478
    for y1, y2, label, items in row_defs:
        _text(d, (40, (y1+y2)//2), label, 31, anchor="lm")
        for i, item in enumerate(items):
            x = x0 + i * (w + gap)
            _box(d, (x, y1, x+w, y2), item,
                 fill=LIGHT if y1 >= 480 else WHITE, size=31)
    for i in range(4):
        x = x0 + i * (w + gap) + w // 2
        for row in range(3):
            start_y = row_defs[row][1]
            end_y = row_defs[row + 1][0]
            _arrow(d, (x, start_y + 7), (x, end_y - 7),
                   fill=RED if i == 1 and row == 2 else INK,
                   dashed=i in (2, 3))
    _note(d, "四条端到端路径共享上层协议；完成事件与唤醒沿同一接口返回", y=945)
    _save(img, out, "architecture_schematic")


def boot(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    xs = [420, 1200, 1980]
    for x, head in zip(xs, ["CPU 0 / BSP", "共享发布区", "CPU 1…N / AP"]):
        _text(d, (x, 55), head, 34)
        d.line((x, 100, x, 865), fill=MID, width=3)
    _box(d, (230, 120, 610, 220), "建立早期页表", size=29)
    _box(d, (230, 255, 610, 355), "初始化内存与 HAL", size=29)
    _box(d, (230, 390, 610, 490), "发布 boot_epoch\nRelease", outline=RED, size=27)
    _box(d, (1010, 390, 1390, 490), "boot_epoch", fill=LIGHT, size=29)
    _arrow(d, (615, 440), (1005, 440), RED)

    _box(d, (1790, 525, 2170, 625), "观察 epoch\nAcquire", outline=RED, size=27)
    _poly_arrow(d, [(1395, 440), (1580, 440), (1580, 575), (1785, 575)], RED)
    _box(d, (1790, 660, 2170, 760), "登记 online bit", size=29)
    _arrow(d, (1980, 630), (1980, 655))
    _box(d, (1010, 795, 1390, 895), "形成 ONLINE_MASK", fill=LIGHT, size=29)
    _poly_arrow(d, [(1785, 710), (1580, 710), (1580, 845), (1395, 845)], INK)
    _text(d, (650, 850), "时间方向", 24, fill=GRAY)
    _arrow(d, (650, 810), (650, 895), GRAY)
    _note(d, "在线核事实建立后，调度、IPI 与 TLB 协议才能选择目标", y=920)
    _save(img, out, "boot_multicore")


def executor(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    for i, x in enumerate((90, 850, 1610)):
        _box(d, (x, 110, x+650, 820), "", dashed=True)
        _text(d, (x+325, 145), f"CPU {i}", 34)
        _box(d, (x+65, 220, x+585, 500), "", fill=LIGHT, size=30)
        _text(d, (x+325, 260), "本地 runnable 队列", 29)
        for k in range(4):
            _box(d, (x+80+k*125, 330, x+175+k*125, 430), f"T{i*4+k+1}", size=25)
        _box(d, (x+75, 605, x+310, 720), "Running", size=29)
        _box(d, (x+365, 605, x+575, 720), "idle bit", size=29)
        _arrow(d, (x+190, 505), (x+190, 598), RED if i == 1 else INK)
    _arrow(d, (745, 300), (845, 300), GRAY, dashed=True)
    _arrow(d, (1505, 300), (1605, 300), GRAY, dashed=True)
    _text(d, (795, 260), "steal", 23, fill=GRAY)
    _text(d, (1555, 260), "steal", 23, fill=GRAY)
    _note(d, "wake：IDLE/RUNNING → QUEUED；只有成功转换者执行入队", y=875, fill=RED)
    _save(img, out, "executor_queues")


def task_lifecycle(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    states = ["Runnable", "Running", "Waiting", "Exiting", "Zombie", "Reaped"]
    xs = [70, 455, 840, 1225, 1610, 1995]
    for i, (x, s) in enumerate(zip(xs, states)):
        _box(d, (x, 120, x+300, 245), s, fill=LIGHT if i in (2, 4) else WHITE, size=29)
        if i < len(xs)-1:
            _arrow(d, (x+300, 182), (xs[i+1], 182), RED if i >= 3 else INK)
    _poly_arrow(d, [(990, 260), (990, 390), (220, 390), (220, 255)],
                GRAY, dashed=True)
    _text(d, (610, 360), "事件完成 / wake", 27, fill=GRAY)
    _box(d, (180, 520, 690, 740), "TaskBlock\n调度与架构上下文", size=31)
    _box(d, (945, 520, 1455, 740), "ThreadSet\nlive / exit / cleanup", fill=LIGHT, size=31)
    _box(d, (1710, 520, 2220, 740), "Process resources\nmm / fd / signal", size=31)
    _arrow(d, (690, 630), (945, 630))
    _arrow(d, (1455, 630), (1710, 630))
    _note(d, "最后线程完成清理后，唯一发布者使父进程 wait 可见", y=850, fill=RED)
    _save(img, out, "task_lifecycle")


def ipc_wait(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    _box(d, (900, 330, 1500, 600), "事件对象\nstate + sequence", fill=LIGHT, size=35)
    left_nodes = [(100, 180, "futex waiter"), (100, 600, "pipe waiter")]
    right_nodes = [(1800, 180, "timer / signal"), (1800, 600, "IRQ / device")]
    for x, y, text in left_nodes + right_nodes:
        _box(d, (x, y, x+500, y+150), text, size=31)
    # Wait registrations and event publishers use separate buses and ports.
    d.line((760, 255, 760, 675), fill=INK, width=4)
    for _, y, _ in left_nodes:
        _segment(d, (605, y+75), (760, y+75), INK)
    _arrow(d, (765, 420), (895, 420), INK)
    _text(d, (760, 135), "wait registration", 25)

    d.line((1640, 255, 1640, 675), fill=RED, width=4)
    for _, y, _ in right_nodes:
        _segment(d, (1795, y+75), (1640, y+75), RED)
    _arrow(d, (1635, 510), (1505, 510), RED)
    _text(d, (1640, 135), "event publish", 25, fill=RED)
    _box(d, (900, 700, 1500, 830), "WakerCell / pending bit", size=31)
    _arrow(d, (1200, 600), (1200, 700), RED)
    _note(d, "锁内登记与摘取；锁外 wake", y=900)
    _save(img, out, "ipc_wait_graph")


def signal_frame(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    x1, x2 = 420, 1420
    blocks = [
        (100, 255, "原用户栈内容", WHITE),
        (255, 360, "返回跳板", LIGHT),
        (360, 515, "ucontext / signal mask", WHITE),
        (515, 630, "siginfo_t", WHITE),
        (630, 775, "通用寄存器 + FP/向量扩展", LIGHT),
        (775, 875, "对齐后的 SP", WHITE),
    ]
    for y1, y2, text, fill in blocks:
        _box(d, (x1, y1, x2, y2), text, fill=fill, size=30)
    _text(d, (385, 105), "高地址", 25, fill=GRAY, anchor="rm")
    _text(d, (385, 870), "低地址", 25, fill=GRAY, anchor="rm")
    _arrow(d, (275, 150), (275, 830), RED)
    _text(d, (225, 490), "栈增长", 27, fill=RED,
          anchor="mm", align="center")
    _box(d, (1780, 150, 2280, 370), "sigaltstack\n可选目标区域",
         dashed=True, size=30)
    _poly_arrow(d, [(1775, 260), (1600, 260), (1600, 307), (1425, 307)],
                GRAY, dashed=True)
    _box(d, (1780, 610, 2280, 790), "sigreturn\n验证并成对恢复",
         fill=LIGHT, size=30)
    _poly_arrow(d, [(1775, 700), (1600, 700), (1600, 565), (1425, 565)],
                INK)
    _note(d, "备用栈只改变帧的落点；构造与恢复仍遵守同一份成对协议", y=910)
    _save(img, out, "signal_frame_layout")


def address_space(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    _box(d, (70, 90, 600, 850), "", dashed=True)
    _text(d, (335, 130), "用户虚拟地址", 29)
    for y, text, fill in [(205, "栈", LIGHT), (350, "共享库 / mmap", WHITE),
                          (495, "堆", LIGHT), (640, "ELF text / data", WHITE)]:
        _box(d, (140, y, 530, y+100), text, fill=fill, size=27)
    _box(d, (800, 150, 1370, 400),
         "VMA RangeMap\n[start, end)\n权限 / backing", size=31)
    _box(d, (800, 570, 1370, 820),
         "多级页表\nVPN → PPN + flags", fill=LIGHT, size=31)
    _box(d, (1650, 90, 2250, 850), "", dashed=True)
    _text(d, (1950, 130), "物理页", 29)
    for i, text in enumerate(["匿名页", "文件缓存页", "共享零页", "页表页"]):
        _box(d, (1730, 205+i*135, 2170, 305+i*135), text,
             fill=LIGHT if i % 2 else WHITE, size=25)
    _arrow(d, (605, 300), (795, 275), RED)
    _arrow(d, (605, 690), (795, 695))
    _poly_arrow(d, [(1375, 275), (1505, 275), (1505, 390), (1725, 390)],
                GRAY, dashed=True)
    _poly_arrow(d, [(1375, 695), (1515, 695), (1515, 660), (1725, 660)],
                RED)
    _note(d, "VMA 决定语义；PTE 提交翻译；物理页保存内容", y=905)
    _save(img, out, "address_space_layout")


def page_lifecycle(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    states = [
        (60, 340, "Free"),
        (430, 790, "Prepared"),
        (850, 1300, "Mapped / Cached"),
        (1360, 1730, "Unmapped"),
        (1820, 2320, "Reclaimed"),
    ]
    y1, y2 = 190, 350
    for i, (x1, x2, text) in enumerate(states):
        _box(d, (x1, y1, x2, y2), text,
             fill=LIGHT if i in (1, 3) else WHITE, size=30)
        if i < len(states)-1:
            _arrow(d, (x2+5, (y1+y2)//2), (states[i+1][0]-5, (y1+y2)//2),
                   RED if i in (1, 3) else INK)
    _box(d, (880, 610, 1460, 780), "DMA / I/O ownership", dashed=True, size=31)
    _arrow(d, (1075, y2+5), (1075, 605), GRAY, dashed=True)
    _poly_arrow(d, [(1465, 695), (1545, 695), (1545, 355)],
                GRAY, dashed=True)
    _poly_arrow(d, [(2070, 185), (2070, 90), (200, 90), (200, 185)],
                GRAY, dashed=True)
    _text(d, (520, 65), "重新进入空闲页池", 25, fill=GRAY)
    _note(d, "发布前可以回滚；翻译确认或设备完成后才允许回收", y=875, fill=RED)
    _save(img, out, "page_lifecycle")


def tlb(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    xs = [420, 1200, 1980]
    for x, text in zip(xs, ["修改核 CPU 0", "目标核 CPU 1", "目标核 CPU 2"]):
        _text(d, (x, 55), text, 32)
        d.line((x, 95, x, 900), fill=MID, width=3)
    _box(d, (250, 120, 590, 220), "写 PTE · Release", outline=RED, size=27)
    _box(d, (250, 275, 590, 390), "request + generation", size=27)
    _arrow(d, (420, 225), (420, 270), RED)

    for x in (1200, 1980):
        _box(d, (x-175, 485, x+175, 585), "mailbox drain", fill=LIGHT, size=27)
        _box(d, (x-175, 635, x+175, 735), "local invalidate", size=27)
        _arrow(d, (x, 590), (x, 630))

    # Request bus stays between event rows; branch arrows enter boxes from above.
    d.line((420, 395, 420, 435), fill=RED, width=4)
    d.line((420, 435, 1980, 435), fill=RED, width=4)
    for x in (1200, 1980):
        _arrow(d, (x, 435), (x, 480), RED)
    _text(d, (820, 410), "doorbell：空 → 非空", 24, fill=RED)

    _box(d, (250, 735, 590, 835), "等待全部 ACK", fill=LIGHT, size=27)
    # ACK bus stays below invalidate boxes and terminates at the wait box boundary.
    for x in (1200, 1980):
        d.line((x, 740, x, 785), fill=INK, width=4)
    d.line((1980, 785, 600, 785), fill=INK, width=4)
    _arrow(d, (600, 785), (595, 785), INK)
    _box(d, (250, 850, 590, 930), "回收旧页", outline=RED, size=27)
    _arrow(d, (420, 840), (420, 845), RED)
    _text(d, (1470, 895), "mailbox 保存权威请求；IPI 只表达空 → 非空边沿", 27, fill=GRAY)
    _save(img, out, "tlb_shootdown")


def pagecache(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    states = [(70, "Absent"), (590, "Filling"), (1110, "Ready"), (1630, "Dirty")]
    for i, (x, text) in enumerate(states):
        _box(d, (x, 170, x+360, 310), text, fill=LIGHT if text in ("Filling", "Dirty") else WHITE, size=30)
        if i < len(states)-1:
            _arrow(d, (x+360, 240), (states[i+1][0], 240), RED if i == 0 else INK)
    # Writeback return is routed above the state row.
    _poly_arrow(d, [(1810, 165), (1810, 90), (1290, 90), (1290, 165)],
                GRAY, dashed=True)
    _text(d, (1550, 65), "writeback 完成", 25, fill=GRAY)

    _box(d, (500, 600, 960, 770), "leader\n唯一执行读盘", size=30)
    _box(d, (1480, 600, 1980, 770), "followers\n等待同一 slot", size=30)
    _arrow(d, (770, 315), (770, 595), RED)
    _poly_arrow(d, [(965, 685), (1230, 685), (1230, 315)],
                RED)
    _poly_arrow(d, [(1290, 315), (1290, 520), (1730, 520), (1730, 595)], INK)
    _note(d, "leader 失败或取消时发布 error，并唤醒全部 follower", y=875, fill=RED)
    _save(img, out, "pagecache_singleflight")


def virtio(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    nodes = [
        (35, "IoRequest\ntoken + DMA", 320),
        (400, "descriptor table\n[id, addr, len]", 360),
        (805, "avail ring\npublish id", 300),
        (1150, "device\nconsume / execute", 330),
        (1525, "used ring\nid + status", 320),
        (1890, "Completion\nwake waiter", 470),
    ]
    y1, y2 = 340, 560
    for i, (x, text, w) in enumerate(nodes):
        _box(d, (x, y1, x+w, y2), text,
             fill=LIGHT if i in (1, 4) else WHITE, size=28)
        if i < len(nodes)-1:
            _arrow(d, (x+w+5, (y1+y2)//2), (nodes[i+1][0]-5, (y1+y2)//2),
                   RED if i in (1, 3) else INK)
    _text(d, (1200, 170), "驱动拥有 free descriptor；设备拥有已发布 descriptor", 31)
    _note(d, "IRQ 只消费 used id；Completion 唯一完成请求并唤醒 waiter", y=760, fill=RED)
    _save(img, out, "virtio_descriptor_flow")


def network(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    nodes = [(30, "VirtIO RX/TX", 330),
             (400, "flow hash\nowner CPU", 330),
             (770, "每核 poll", 310),
             (1120, "协议栈\nIP / TCP / UDP", 360),
             (1520, "socket 状态\n队列 + readiness", 390),
             (1950, "Waker\n用户任务", 400)]
    for i, (x, text, width) in enumerate(nodes):
        _box(d, (x, 330, x+width, 560), text,
             fill=LIGHT if i in (1, 3, 4) else WHITE, size=27)
        if i < len(nodes)-1:
            _arrow(d, (x+width+5, 445), (nodes[i+1][0]-5, 445),
                   RED if i == 4 else INK)
    _box(d, (570, 680, 1830, 810),
         "RX：连接归属决定处理核　　TX：Completion 唤醒发送者",
         dashed=True, size=28)
    # The explanation belongs to the per-core poll node.  A straight centered
    # connector is easier to read than the previous gratuitous dog-leg.
    _poly_arrow(d, [(925, 565), (925, 675)], GRAY, dashed=True)
    _note(d, "中断只发布工作；协议解析与套接字推进发生在任务上下文", y=890)
    _save(img, out, "network_poll_path")


def trap(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    _box(d, (50, 350, 390, 590), "硬件陷入\n保存最小状态", size=30)
    _box(d, (500, 350, 850, 590), "TrapFrame\n完整上下文", fill=LIGHT, size=30)
    _box(d, (960, 380, 1250, 560), "Cause\n分类", size=30)
    _arrow(d, (395, 470), (495, 470), RED)
    _arrow(d, (855, 470), (955, 470))
    branches = [(1400, 80, "系统调用"), (1400, 290, "缺页 / 同步异常"),
                (1400, 500, "IRQ / timer"), (1400, 710, "IPI")]
    branch_centers = []
    for x, y, text in branches:
        _box(d, (x, y, x+360, y+135), text, size=27)
        cy = y + 67
        branch_centers.append(cy)
        _poly_arrow(d, [(1255, 470), (1320, 470), (1320, cy), (1395, cy)],
                    RED if "缺页" in text else INK)
    # Every branch returns to one merge bus outside all nodes.
    d.line((1850, branch_centers[0], 1850, branch_centers[-1]), fill=GRAY, width=4)
    for cy in branch_centers:
        _segment(d, (1765, cy), (1850, cy), GRAY, dashed=True)
    _box(d, (1970, 350, 2350, 590), "恢复 / 调度\n返回用户态", fill=LIGHT, size=29)
    _arrow(d, (1855, 470), (1965, 470), GRAY, dashed=True)
    _note(d, "同步异常必须形成确定结果；异步中断只发布完成事实", y=895)
    _save(img, out, "trap_dispatch")


def ipi(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    for i, x in enumerate((120, 900, 1680)):
        _box(d, (x, 170, x+600, 720), "", dashed=True, size=30)
        _text(d, (x+300, 220), f"CPU {i}", 31)
        _box(d, (x+100, 285, x+500, 370), "resched bit", fill=LIGHT, size=27)
        _box(d, (x+100, 430, x+500, 515), "TLB mailbox", size=27)
        _box(d, (x+100, 575, x+500, 660), "stop bit", fill=LIGHT, size=27)

    # Authoritative request and ACK use dedicated lanes in the inter-CPU gaps.
    # Endpoints are anchored to the mailbox boxes, so neither route collides
    # with a dashed CPU boundary or appears to enter an unrelated object.
    _poly_arrow(d, [(625, 472), (790, 472), (790, 100), (1610, 100),
                    (1610, 472), (1775, 472)], INK)
    _text(d, (1200, 72), "request", 24)
    _poly_arrow(d, [(1775, 505), (1610, 505), (1610, 805), (790, 805),
                    (790, 505), (625, 505)], GRAY, dashed=True)
    _text(d, (1200, 838), "ACK", 24, fill=GRAY)
    # Doorbell is an edge notification between reschedule bits, not a message
    # addressed to the CPU container itself.  A small white bridge separates
    # it from the vertical request lane at x=790.
    d.rectangle((778, 315, 802, 339), fill=WHITE)
    _arrow(d, (625, 327), (995, 327), RED)
    _text(d, (810, 285), "doorbell", 24, fill=RED)
    _note(d, "通知允许合并；mailbox 中的范围、generation 与请求身份不可丢失", y=900)
    _save(img, out, "ipi_mailbox")


def performance(out):
    img = _canvas(h=1080)
    d = ImageDraw.Draw(img)
    panels = [
        (100, 1130, "（a）RISC-V64 · 16 GiB / 8 vCPU",
         1534.63, 1616.09, 5.04),
        (1270, 2300, "（b）LoongArch64 · 36 GiB / 12 vCPU",
         1389.66, 1985.21, 30.00),
    ]
    max_time = 2200.0
    for left, right, title, ryos, linux, reduction in panels:
        axis_left, axis_right = left + 160, right - 35
        axis_y = 810
        _text(d, ((left+right)//2, 80), title, 29)
        d.line((axis_left, 170, axis_left, axis_y), fill=INK, width=3)
        d.line((axis_left, axis_y, axis_right, axis_y), fill=INK, width=3)
        scale = (axis_right-axis_left)/max_time
        for value in range(0, 2001, 500):
            x = axis_left + value*scale
            d.line((x, 170, x, axis_y), fill="#E2E2DF", width=2)
            _text(d, (x, 845), str(value), 22, fill=GRAY)
        rows = [
            ("官方 Linux 基线", linux, "#D0D0CC", 300),
            ("RyOS", ryos, INK, 555),
        ]
        for label, value, fill, y in rows:
            _text(d, (axis_left-25, y+65), label, 27, anchor="rm")
            width = value*scale
            d.rectangle((axis_left, y, axis_left+width, y+130), fill=fill,
                        outline=INK, width=3)
            _text(d, (axis_left+width/2, y+65), f"{value:.2f} s", 24,
                  fill=WHITE if fill == INK else INK)
        _text(d, ((axis_left+axis_right)//2, 920), "正式构建时间（s）", 27)
        _text(d, ((left+right)//2, 995), f"低于对应基线 {reduction:.2f}%", 28, fill=RED)
    _text(d, (1200, 1050), "口径：BuildStorm timed elapsed_s；预构建阶段不计入该指标，架构间不作直接速度比较", 24, fill=GRAY)
    _save(img, out, "performance_times")


def source_scale(out):
    img = _canvas(h=1020)
    d = ImageDraw.Draw(img)
    _text(d, (1200, 70), "内核相关源码 102,768 行 / 311 个文件", 34)
    items = [
        ("os", 92513, "内核主体"),
        ("hal", 6734, "双架构硬件抽象"),
        ("user", 2967, "用户态支持"),
        ("utils", 554, "区间与数据结构"),
    ]
    left, right = 430, 2240
    scale = (right-left)/100000
    for i, (name, value, note) in enumerate(items):
        y = 220 + i*170
        _text(d, (390, y+48), name, 30, anchor="rm")
        width = value*scale
        d.rectangle((left, y, left+width, y+96), fill=INK if i == 0 else MID,
                    outline=INK, width=3)
        label_x = min(left+width+18, right-10)
        _text(d, (label_x, y+48), f"{value:,} 行 · {note}", 25, anchor="lm")
    _note(d, "主体由文件系统、系统调用、网络、内存管理与任务系统构成", y=930)
    _save(img, out, "source_scale")


def negative_tlb_pair(out):
    img = _canvas(h=980)
    d = ImageDraw.Draw(img)
    _text(d, (1200, 70), "LoongArch64 invalid→valid 新叶的本地发布", 34)
    nodes = [
        (70, 290, 390, 500, "PTE 提交", "页表锁内写入\n权威 even/odd"),
        (520, 290, 840, 500, "TLBSRCH", "按 ASID + VPPN\n搜索 8 KiB pair"),
        (970, 290, 1290, 500, "TLBRD 校验", "命中且故障半项\n仍为 V=0"),
        (1420, 290, 1740, 500, "TLBWR", "同时写回\n完整偶/奇 PTE"),
        (1870, 290, 2190, 500, "恢复执行", "避免重复异常\n保留本地语义"),
    ]
    for i, (x1, y1, x2, y2, title, body) in enumerate(nodes):
        _box(d, (x1, y1, x2, y2), f"{title}\n{body}", fill=LIGHT if i in (1, 3) else WHITE, size=26)
        if i < len(nodes)-1:
            _arrow(d, (x2+6, 395), (nodes[i+1][0]-6, 395), RED if i == 2 else INK)
    _box(d, (810, 670, 1590, 805), "任一校验失败：精确 INVTLB / 全刷回退", dashed=True, size=28)
    _poly_arrow(d, [(1130, 505), (1130, 615), (1200, 615), (1200, 665)], GRAY, dashed=True)
    _note(d, "仅用于 invalid→valid；权限或 PPN 修改仍执行同步失效与 ACK", y=900, fill=RED)
    _save(img, out, "negative_tlb_pair")


def analysis_loop(out):
    img = _canvas(h=980)
    d = ImageDraw.Draw(img)
    _text(d, (1200, 70), "同一提交、同一镜像、同一工作量边界", 34)
    boxes = [
        (110, 260, 650, 570, "静默完整运行", "功能结果与端到端墙钟\n不解释成本来源"),
        (930, 260, 1470, 570, "内核探针 / Panic", "生命周期、锁序、计数闭合\n会扰动运行时间"),
        (1750, 260, 2290, 570, "QEMU TCG 插件", "动态指令、异常、热点 PC\n墙钟不可直接采用"),
    ]
    for i, (x1, y1, x2, y2, title, body) in enumerate(boxes):
        _box(d, (x1, y1, x2, y2), f"{title}\n\n{body}", fill=LIGHT if i == 1 else WHITE, size=28)
    _poly_arrow(d, [(650, 415), (925, 415)], INK)
    _poly_arrow(d, [(1470, 415), (1745, 415)], INK)
    _poly_arrow(d, [(2020, 575), (2020, 730), (380, 730), (380, 575)], GRAY, dashed=True)
    _text(d, (1200, 775), "热点归因 → 批量实现 → 正负 A/B → 回到静默完整验证", 29, fill=RED)
    _note(d, "脚本先自校验 marker、哈希、边界和报告完整性；数据不闭合则不进入结论", y=900)
    _save(img, out, "analysis_loop")


def signal_fast_path(out):
    img = _canvas(h=980)
    d = ImageDraw.Draw(img)
    _text(d, (1200, 70), "阻塞路径中的 actionable signal 判定", 34)
    _box(d, (90, 230, 920, 650),
         "旧路径\n\n每次 poll 固定扫描 1..=64\n逐个构造 bit 并检查处置\n空 pending 仍支付完整循环",
         fill=LIGHT, size=29)
    _box(d, (1480, 230, 2310, 650),
         "当前路径\n\n一次位图空快检\n只遍历 pending 的置位 bit\n标准位图未命中才查实时队列",
         fill=WHITE, size=29)
    _arrow(d, (930, 440), (1470, 440), RED)
    _text(d, (1200, 380), "空路径 O(64) → O(1)", 29, fill=RED)
    _text(d, (1200, 500), "忽略处置 / mask / RT 队列统一", 25, fill=GRAY)
    _note(d, "旧版两个热基本块合计约 18.2B 条内核指令；优化后退出最高频热点集合", y=850)
    _save(img, out, "signal_fast_path")


def thp_negative_ab(out):
    img = _canvas(h=980)
    d = ImageDraw.Draw(img)
    _text(d, (1200, 70), "RISC-V64 · 相同 BuildStorm 进度边界", 34)
    groups = [("25 个单元", 64, 93, 260), ("50 个单元", 116, 186, 570)]
    left = 550
    scale = 6.5
    for label, base, thp, y in groups:
        _text(d, (500, y+60), label, 29, anchor="rm")
        d.rectangle((left, y, left+base*scale, y+90), fill=INK, outline=INK, width=3)
        d.rectangle((left, y+120, left+thp*scale, y+210), fill=MID, outline=INK, width=3)
        _text(d, (left+base*scale-12, y+45), f"4 KiB {base} s", 23, fill=WHITE, anchor="rm")
        _text(d, (left+thp*scale-12, y+165), f"THP {thp} s", 23, anchor="rm")
        _text(d, (2050, y+105), f"+{(thp/base-1)*100:.1f}%", 29, fill=RED)
    _note(d, "短命、稀疏地址空间使 2 MiB 预分配/清零与 fork 降级无法回本；现场赛分支已移除 THP", y=900)
    _save(img, out, "thp_negative_ab")


def instruction(out):
    img = _canvas(h=1100)
    d = ImageDraw.Draw(img)
    d.rectangle((1720, 35, 1780, 72), fill="#D0D0CC", outline=INK, width=2)
    _text(d, (1800, 53), "优化前", 24, anchor="lm")
    d.rectangle((2010, 35, 2070, 72), fill=INK, outline=INK, width=2)
    _text(d, (2090, 53), "优化后", 24, anchor="lm")

    # Panel (a): only metrics with the same unit.
    _text(d, (660, 110), "（a）内核态客体动态指令（10⁹ 条）", 29)
    left, right = 330, 1250
    d.line((left, 180, left, 900), fill=INK, width=3)
    d.line((left, 900, right, 900), fill=INK, width=3)
    for value in range(0, 9, 1):
        x = left + (right-left)*value/8
        d.line((x, 180, x, 900), fill="#E2E2DF", width=2)
        _text(d, (x, 935), str(value), 22, fill=GRAY)
    labels = ["mailbox drain", "TLB sync", "RangeMap descent"]
    before = [7.192, 3.088, 4.520]
    after = [2.609, 0.997, 0.816]
    for i, (label, a, b) in enumerate(zip(labels, before, after)):
        y = 260+i*210
        _text(d, (left-25, y+58), label, 25, anchor="rm")
        wa = (right-left)*a/8
        wb = (right-left)*b/8
        d.rectangle((left, y, left+wa, y+48), fill="#D0D0CC", outline=INK, width=2)
        d.rectangle((left, y+70, left+wb, y+118), fill=INK, outline=INK, width=2)
        _text(d, (left+wa+12, y+24), f"{a:.3f}", 21, anchor="lm")
        _text(d, (left+wb+12, y+94), f"{b:.3f}", 21, anchor="lm")
        _text(d, (right-5, y+58), f"−{(1-b/a)*100:.1f}%", 24, fill=RED, anchor="rm")

    # Panel (b): IPI has a different unit and therefore a separate axis.
    _text(d, (1840, 110), "（b）IPI 事件（10³ 次）", 29)
    left2, right2 = 1530, 2290
    d.line((left2, 180, left2, 900), fill=INK, width=3)
    d.line((left2, 900, right2, 900), fill=INK, width=3)
    for value in range(0, 801, 100):
        x = left2 + (right2-left2)*value/800
        d.line((x, 180, x, 900), fill="#E2E2DF", width=2)
        _text(d, (x, 935), str(value), 22, fill=GRAY)
    a, b = 766.903, 203.412
    y = 420
    d.rectangle((left2, y, left2+(right2-left2)*a/800, y+70),
                fill="#D0D0CC", outline=INK, width=2)
    d.rectangle((left2, y+115, left2+(right2-left2)*b/800, y+185),
                fill=INK, outline=INK, width=2)
    _text(d, (left2+(right2-left2)*a/800-8, y+35), f"{a:.3f}", 22, anchor="rm")
    _text(d, (left2+(right2-left2)*b/800+10, y+150), f"{b:.3f}", 22, anchor="lm")
    _text(d, ((left2+right2)//2, 690), f"下降 {(1-b/a)*100:.1f}%", 27, fill=RED)
    _text(d, (1200, 1030), "LoongArch64 · 相同 Phase2 工作量边界；不同单位分面展示", 25, fill=GRAY)
    _save(img, out, "instruction_reduction")


def validation(out):
    img = _canvas()
    d = ImageDraw.Draw(img)
    steps = ["双架构编译", "启动与设备", "功能回归", "Phase1 短边界",
             "完整暖盘", "Phase2", "静默完整链"]
    row1 = [(60, 1), (620, 2), (1180, 3), (1740, 4)]
    row2 = [(620, 5), (1180, 6), (1740, 7)]
    for x, num in row1:
        _box(d, (x, 180, x+460, 310), f"{num}  {steps[num-1]}",
             fill=LIGHT if num % 2 == 0 else WHITE, size=28)
    for x, num in row2:
        _box(d, (x, 610, x+460, 740), f"{num}  {steps[num-1]}",
             fill=LIGHT if num % 2 == 0 else WHITE,
             outline=RED if num == 7 else INK, size=28)
    for x, _ in row1[:-1]:
        _arrow(d, (x+465, 245), (x+555, 245))
    _poly_arrow(d, [(1970, 315), (1970, 485), (850, 485), (850, 605)], RED)
    _text(d, (1410, 455), "通过最小边界后进入长线验证", 25, fill=RED)
    for x, _ in row2[:-1]:
        _arrow(d, (x+465, 675), (x+555, 675), RED if x == 1180 else INK)
    _note(d, "失败时停在最小可复现边界；短跑不替代完整回归", y=865)
    _save(img, out, "validation_ladder")


def make_technical_figures(out: Path):
    out.mkdir(parents=True, exist_ok=True)
    generators = (
        source_scale, architecture, boot, executor, task_lifecycle, ipc_wait, signal_frame,
        address_space, page_lifecycle, tlb, pagecache, virtio, network, trap,
        ipi, negative_tlb_pair, analysis_loop, signal_fast_path, thp_negative_ab,
        performance, instruction, validation,
    )
    expected = {f"{name}.png" for name in CAPTIONS}
    for stale in out.glob("*.png"):
        if stale.name not in expected:
            stale.unlink()
    for fn in generators:
        fn(out)
