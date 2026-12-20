// Sample backend for the "本机" section in a normal browser (the client mock
// hands it the `host.` commands without the prefix, and prefixes its events).
import type { Mock } from '../lib/ipc';
import type { Component, Snapshot } from './types';

const now = Math.floor(Date.now() / 1000);
const snap: Snapshot = {
  // ?user: as a non-administrator would see it.
  elevated: !new URLSearchParams(location.search).has('user'),
  computer: 'DESKTOP-C5E71I8',
  version: '0.7.0',
  svc: 'running',
  live: true,
  points_here: true,
  status: {
    server_version: '0.2.0',
    listen: '[::]:47100',
    listen_error: '',
    host: { running: true, console_session: 1, stream: '1920x1080@60 · hevc 4:4:4 · nvenc' },
    session: { client_name: 'DESKTOP-DEV', client_version: '0.2.0', remote_addr: '100.64.0.3:52011', since_unix: now - 42 * 60 },
    viewers: [{ client_name: '笔记本', client_version: '0.2.0', remote_addr: '100.64.0.9:50122', since_unix: now - 5 * 60 }],
    recent: [
      { unix: now - 42 * 60, kind: 'connected', text: 'DESKTOP-DEV（100.64.0.3）已连接' },
      { unix: now - 95 * 60, kind: 'disconnected', text: 'DESKTOP-DEV 断开：网络中断' },
      { unix: now - 26 * 3600, kind: 'pairing_failed', text: '100.64.0.9 配对失败：配对码错误' },
      { unix: now - 27 * 3600, kind: 'service', text: '服务已启动' },
    ],
  },
  code: 'K7QM-2XRA-9PLE-4TCD-HW8N-3JFV',
  fingerprint: '3205 4309 b911 ee42 2458 2fe7 9fc1 1c44',
  invite: {
    link: 'nyaremote://pair?v=1&n=DESKTOP-C5E71I8&a=frp.example.com:7000,192.168.1.20:47100,100.64.0.2:47100&c=K7QM2XRA9PLE4TCDHW8N3JFV',
    // A stand-in pattern (the real one comes from the app).
    qr: `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 21 21" shape-rendering="crispEdges"><rect width="21" height="21" fill="#fff"/>${Array.from({ length: 441 }, (_, i) => ((i * 7919) % 13 < 6 ? `<rect x="${i % 21}" y="${Math.floor(i / 21)}" width="1" height="1"/>` : '')).join('')}</svg>`,
    addresses: ['frp.example.com:7000', '192.168.1.20:47100', '100.64.0.2:47100'],
  },
  config: { port: 47100, bind: '::', name: '', encoder: 'auto', office_bitrate_kbps: 0, game_bitrate_kbps: 0, max_fps: 144, audio: true, log_level: 'info', check_updates: true, update_channel: 'stable', public_address: 'frp.example.com:7000' },
  encoders: ['auto', 'nvenc', 'qsv', 'amf', 'software'],
  clients: [
    { fingerprint: 'a81c2f0d9e6b4471c0de55aa', name: 'DESKTOP-DEV', paired_at: '2026-09-27 17:05' },
    { fingerprint: '5e09bb1273ac4f0e991234cd', name: 'LAPTOP-HOME', paired_at: '2026-09-20 21:40' },
  ],
  load_error: null,
  busy: null,
  log_dir: 'C:\\ProgramData\\NyaRemoteControl\\logs',
};

const components: Component[] = [
  { id: 'vdd', name: '虚拟显示器', product: 'Virtual Display Driver 25.7.23', purpose: '在被控端新建显示器：分辨率跟随客户端窗口、多屏、隐私屏（本机显示器黑屏、本机键鼠屏蔽）。需要服务模式', status: '平时停用，有客户端需要时自动启用', installed: true, url: 'https://github.com/VirtualDrivers/Virtual-Display-Driver/releases', note: '免费开源；平时保持停用，不影响本机显示器' },
  { id: 'cable', name: '虚拟声卡', product: 'VB-Cable', purpose: '把客户端麦克风送进被控端：客户端工具条打开“麦克风”，打开期间“CABLE Output”自动成为被控端默认麦克风', status: null, installed: false, url: 'https://vb-audio.com/Cable/', note: '捐赠软件（安装即表示同意 VB-Audio 许可），需联网从官网下载；安装后需要重启一次' },
  { id: 'vigem', name: '手柄', product: 'ViGEmBus 1.22.0', purpose: '客户端的手柄在被控端显示为 Xbox 手柄', status: '驱动已加载', installed: true, url: 'https://github.com/nefarius/ViGEmBus/releases', note: '免费；作者已停止维护，但仍可用' },
  { id: 'usbip', name: 'USB 透传', product: 'usbip-win2 0.9.8.1', purpose: 'U 盾、加密狗等 USB 设备从客户端透传到被控端', status: null, installed: false, url: 'https://github.com/vadimgrn/usbip-win2/releases', note: '客户端另需 usbipd-win' },
  { id: 'winfsp', name: '文件夹挂载', product: 'WinFsp 2025 (2.1)', purpose: '客户端共享的文件夹出现在被控端的一个盘符里，被控端的程序可以直接打开、保存客户端的文件', status: null, installed: false, url: 'https://github.com/winfsp/winfsp/releases', note: '免费开源（GPLv3，含开源软件例外）；客户端在“连接设置 → 共享文件夹”里选择文件夹' },
  { id: 'printer', name: '打印到客户端', product: 'Windows 自带的 Microsoft Print to PDF', purpose: '被控端添加一台打印机“打印到 NyaRemoteControl 客户端”：打印的内容以 PDF 发给正在操作的客户端，用客户端的打印机打出来', status: null, installed: false, url: 'https://learn.microsoft.com/windows/client-management/', note: '不需要下载；需要服务模式。客户端可以选择直接打印、打开 PDF 或只保存' },
];

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

export const mock: Mock = async (cmd, args, emit) => {
  await wait(100);
  switch (cmd) {
    case 'snapshot':
      return structuredClone(snap);
    case 'svc': {
      const label = { install: '安装服务', uninstall: '卸载服务', start: '启动服务', stop: '停止服务', restart: '重启服务' }[args.action as string] ?? '';
      snap.busy = label;
      emit('snapshot', structuredClone(snap));
      await wait(1200);
      snap.busy = null;
      if (args.action === 'stop') { snap.svc = 'stopped'; snap.live = false; }
      if (args.action === 'start' || args.action === 'restart' || args.action === 'install') { snap.svc = 'running'; snap.live = true; }
      if (args.action === 'uninstall') { snap.svc = 'not_installed'; snap.live = false; }
      emit('snapshot', structuredClone(snap));
      return `${label}完成`;
    }
    case 'enable':
      snap.busy = '开启远程控制';
      emit('snapshot', structuredClone(snap));
      await wait(1200);
      snap.busy = null;
      snap.svc = 'running';
      snap.live = true;
      emit('snapshot', structuredClone(snap));
      return '已开启远程控制：服务已安装并启动';
    case 'reset_code':
      snap.code = 'Q2WE-8RTY-4UIO-PL9K-3JHG-7FDS';
      emit('snapshot', structuredClone(snap));
      return '已生成新配对码，已生效';
    case 'set_config':
      snap.config = args.config;
      return '设置已保存并生效';
    case 'remove_client':
      snap.clients = snap.clients.filter((c) => c.fingerprint !== args.fingerprint);
      emit('snapshot', structuredClone(snap));
      return '已移除';
    case 'disconnect':
      snap.status!.session = null;
      snap.status!.viewers = [];
      emit('snapshot', structuredClone(snap));
      return '已断开';
    case 'components':
      await wait(500);
      return structuredClone(components);
    case 'install':
      emit('install', { current: '虚拟声卡', status: '正在下载…', log: [], reboot: false, done: false });
      setTimeout(() => emit('install', { current: null, status: '', log: [{ error: false, text: '虚拟声卡 安装完成（需要重启）' }], reboot: true, done: true }), 1500);
      return { current: '虚拟声卡', status: '准备中…', log: [], reboot: false, done: false };
    case 'diag':
      await wait(1200);
      return '== NyaRemoteControl 被控端诊断 ==\n\n-- 显卡 --\n[0] NVIDIA GeForce GTX 1650 vendor=10de\n\n-- 显示器 --\nid=1 \\\\.\\DISPLAY1 1920x1080 @(0,0) 60Hz 主显示器=true\n虚拟显示器驱动：已安装（未启用，连接时按需启用）';
    case 'log':
      return Array.from({ length: 40 }, (_, i) => `2026-09-29T02:${String(i).padStart(2, '0')}:00Z  INFO nya_server::${args.name}: 示例日志 ${i}`).join('\n');
    default:
      return null;
  }
};
