// Shapes exchanged with nya-client (client/src/app/launcher.rs).
import type { UpdateChannel, UpdateInfo } from '../lib/UpdateCard.svelte';
export type { UpdateChannel };

export type SharedFolder = { path: string; name: string; read_only: boolean };

export type RelayEntry = {
  server: string;
  token: string;
  enabled: boolean;
};

export type RelayStatus = {
  server: string;
  state: 'disabled' | 'connecting' | 'online' | 'auth_error' | 'offline' | string;
  rtt_ms: number | null;
  message: string;
};

export type DiscoveredHost = {
  fingerprint: string;
  fingerprint_short: string;
  name: string;
  platform: string;
  lan_addrs: string[];
  relay: string;
};

export type Defaults = {
  mode: string; // office | game
  fullscreen: boolean;
  display: number;
  bitrate_kbps: number;
  unlimited_bitrate: boolean;
  bitrate_policy: string; // auto | quality | balanced | smooth | fixed
  video_transport: string; // auto | stream | datagram
  max_fps: number;
  encoder: string;
  codec: string;
  chroma: string;
  audio: boolean;
  clipboard: boolean;
  hw_decode: boolean;
  vd_count: number;
  physical_off: boolean;
  block_input: boolean;
  vd_size: string; // window | screen | fixed
  vd_width: number;
  vd_height: number;
  vd_scale: boolean;
  /** Every host display in its own window. */
  multi_window: boolean;
  /** Microphone on after connecting. */
  mic: boolean;
  /** Keyboard captured after connecting. */
  grab_keyboard: boolean;
  /** Folders shown on the host as a drive. */
  shared_folders: SharedFolder[];
  print_mode: string; // print | open | save
  /** HDR10 video when both the host desktop and this monitor are HDR. */
  hdr: boolean;
  /** How the session travels: auto | udp | tcp (QUIC over TCP). */
  transport: string;
  /** Routing path preference: auto (Direct -> P2P -> Relay) | direct | p2p | relay. */
  route_mode?: string;
  /** Preferred relay server address ('' = auto / lowest RTT). */
  preferred_relay?: string;
  /** macOS client: swap Command and Control keys for this host. */
  swap_cmd_ctrl?: boolean;
};

export type ActiveSession = {
  id: string;
  name: string;
  address: string;
  path_short?: string;
};

export type Host = {
  name: string;
  address: string;
  paired: boolean;
  /** Unix seconds, 0 = never. */
  last_connected: number;
  /** The name the host gives itself ('' until connected). */
  server_name: string;
  /** Named on this computer (otherwise follows server_name). */
  custom_name: boolean;
  /** Own connection settings; null = the defaults. */
  settings: Defaults | null;
  /** Short human-readable certificate fingerprint (e.g. 3F2A-91C0-77DE-0B14) when paired. */
  fingerprint_short?: string;
  /** Live presence from discovery_key: true = online, false = offline, null/undefined = unknown. */
  online?: boolean | null;
  /** Currently connected in an active remote session on this client. */
  connected?: boolean;
};

export type ClientState = {
  version: string;
  /** This computer's name as hosts show it. */
  computer: string;
  /** Set on this computer ('' = the computer name). */
  client_name: string;
  computer_name: string;
  /** Look for a new version at start. */
  check_updates: boolean;
  /** Release channel: 'stable' | 'beta' (defaults to 'beta' on pre-release builds, else 'stable'). */
  update_channel?: UpdateChannel;
  /** Closing the window keeps the program in the tray. */
  close_to_tray: boolean;
  /** Starts with Windows (this user's sign-in), into the tray. */
  autostart: boolean;
  /** Open multiple simultaneous remote sessions merged into tabs instead of separate windows. */
  tabbed_sessions?: boolean;
  /** Active remote sessions currently running in this client process. */
  active_sessions?: ActiveSession[];
  update: UpdateInfo;
  /** Hardware decoding summary of this computer. */
  decode: string;
  hosts: Host[];
  defaults: Defaults;
  /** Host platform of this client app ('windows' when omitted). */
  platform?: 'windows' | 'macos';
  /** Configured P2P hole-punching / relay servers. */
  relays?: RelayEntry[];
  /** Optional zero-knowledge passphrase to discover own online hosts end-to-end encrypted. */
  discovery_key?: string;
  /** Latest status of configured relays. */
  relay_status?: RelayStatus[];
  /** Unpaired online computers discovered under the same discovery_key. */
  discovered?: DiscoveredHost[];
};

/** Where a connection attempt is. */
export type Phase =
  | { phase: 'idle' }
  | { phase: 'connecting'; label: string }
  | { phase: 'pairing'; label: string }
  | { phase: 'pin_changed'; label: string }
  | { phase: 'verify'; label: string; fingerprint: string }
  /** A pairing link was opened (clicked): connect? */
  | { phase: 'invite'; label: string; addresses: string[] };

/** A pairing link (`nyaremote://pair?…`) somewhere in the text? */
export const isPairLink = (s: string) => /nyaremote:\/\//i.test(s);

/** Host management dialog that is open. */
export type Local =
  | { kind: 'add' }
  | { kind: 'rename'; host: Host }
  | { kind: 'edit_address'; host: Host }
  | { kind: 'delete'; host: Host }
  | null;

export const isFpAddr = (a: string) => /^fp:/i.test(a.trim());

export function ago(unix: number): string {
  if (!unix) return '从未连接';
  const s = Date.now() / 1000 - unix;
  if (s < 60) return '刚刚';
  if (s < 3600) return `${Math.floor(s / 60)} 分钟前`;
  if (s < 86400) return `${Math.floor(s / 3600)} 小时前`;
  if (s < 86400 * 30) return `${Math.floor(s / 86400)} 天前`;
  return new Date(unix * 1000).toLocaleDateString('zh-CN');
}

/** Stable colour for a device card, from its name. */
export function hue(name: string): number {
  let h = 7;
  for (const c of name) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return h % 360;
}
