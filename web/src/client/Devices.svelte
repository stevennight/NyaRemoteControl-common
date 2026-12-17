<script lang="ts">
  import Icon from '../lib/Icon.svelte';
  import Menu from '../lib/Menu.svelte';
  import { call, errorText } from '../lib/ipc';
  import { toast } from '../lib/notify.svelte';
  import { ago, hue, isFpAddr, type ClientState, type DiscoveredHost, type Host } from './types';

  let {
    cs,
    onadd,
    onrename,
    oneditaddr,
    ondelete,
    onsettings,
    onrefresh,
  }: {
    cs: ClientState;
    onadd: () => void;
    onrename: (h: Host) => void;
    oneditaddr: (h: Host) => void;
    ondelete: (h: Host) => void;
    onsettings: (h: Host) => void;
    onrefresh: (s: ClientState) => void;
  } = $props();

  let address = $state('');
  let refreshing = $state(false);

  function connect(target: string, name?: string) {
    call('connect', { address: target, name: name ?? null }).catch((e) => toast(errorText(e), 'error'));
  }

  function focusHost(target: string) {
    call('focus_host', { address: target }).catch((e) => toast(errorText(e), 'error'));
  }

  async function disconnectHost(target: string) {
    try {
      const next = await call<ClientState | null>('disconnect_host', { address: target });
      if (next) onrefresh(next);
    } catch (e) {
      toast(errorText(e), 'error');
    }
  }

  function connectDiscovered(d: DiscoveredHost) {
    call('connect', { address: `fp:${d.fingerprint}`, name: d.name }).catch((e) => toast(errorText(e), 'error'));
  }

  async function refresh() {
    refreshing = true;
    try {
      onrefresh(await call<ClientState>('refresh_discovery'));
    } catch (e) {
      toast(errorText(e), 'error');
    } finally {
      refreshing = false;
    }
  }

  function quick(e: SubmitEvent) {
    e.preventDefault();
    const a = address.trim();
    if (a) connect(a);
  }

  function copy(text: string, label = '已复制地址') {
    navigator.clipboard.writeText(text).then(() => toast(label, 'ok'));
  }

  const hasRelays = $derived((cs.relays?.filter((r) => r.enabled && r.server.trim()).length ?? 0) > 0);
  const discovered = $derived(cs.discovered ?? []);
  const activeSessions = $derived(cs.active_sessions ?? []);
</script>

<div class="head">
  <h2>设备</h2>
  <span class="sub">{cs.hosts.length} 台</span>
  <div class="right">
    {#if hasRelays}
      <button class="btn ghost" onclick={refresh} disabled={refreshing} title="从中继节点刷新在线状态">
        <Icon name="refresh" size={15} />{refreshing ? '刷新中…' : '刷新在线'}
      </button>
    {/if}
    <button class="btn" onclick={onadd}><Icon name="plus" size={16} />添加设备</button>
  </div>
</div>

{#if cs.update.state === 'available'}
  <div class="banner info upd">
    <Icon name="download" /><span class="grow">有新版本 {cs.update.latest}（当前 {cs.update.current}）</span>
    <button class="btn sm primary" onclick={() => call('update_apply').catch((e) => toast(errorText(e), 'error'))}>立即更新</button>
  </div>
{:else if cs.update.state === 'downloading' || cs.update.state === 'installing'}
  <div class="banner info upd">
    <Icon name="download" /><span class="grow">{cs.update.state === 'downloading' ? `正在下载 ${cs.update.latest}：${cs.update.progress}%` : cs.update.message}</span>
  </div>
{/if}

<form class="quick card" onsubmit={quick}>
  <Icon name="link" />
  <input bind:value={address} placeholder="输入地址直接连接（如 192.168.1.20、host:47100），或粘贴配对链接" aria-label="地址" spellcheck="false" />
  <button class="btn primary" type="submit" disabled={!address.trim()}>连接</button>
</form>

{#if activeSessions.length > 0}
  <div class="active-bar card">
    <div class="active-head">
      <span class="pulse"></span>
      <b>正在连接 {activeSessions.length} 台远程设备</b>
      <span class="sub">可同时连接其他设备，或点击快速切回对应远程窗口</span>
    </div>
    <div class="active-list">
      {#each activeSessions as s (s.id)}
        <div class="active-pill">
          <button class="active-main" onclick={() => focusHost(s.id)} title="切换到 {s.name} 的远程窗口">
            <Icon name="monitor" size={14} />
            <span class="active-name">{s.name}</span>
            {#if s.path_short}<span class="active-path">{s.path_short}</span>{/if}
          </button>
          <button class="active-close" onclick={() => disconnectHost(s.id)} title="断开 {s.name}" aria-label="断开 {s.name}">
            <Icon name="x" size={13} />
          </button>
        </div>
      {/each}
    </div>
  </div>
{/if}

{#if cs.hosts.length}
  <div class="section-title">已保存的设备</div>
{/if}
<div class="grid">
  {#each cs.hosts as h (h.address)}
    <div class="card dev" class:connected={h.connected}>
      <button class="thumb" style:--h={hue(h.name)} onclick={() => (h.connected ? focusHost(h.address) : connect(h.address))} aria-label="{h.connected ? '切换到' : '连接'} {h.name}">
        <span class="initial">{h.name.slice(0, 1).toUpperCase()}</span>
        {#if h.connected}
          <span class="presence live" title="当前已连接">已连接</span>
        {:else if h.online === true}
          <span class="presence on" title="中继在线">在线</span>
        {:else if h.online === false}
          <span class="presence off" title="未在中继节点检测到心跳（局域网仍可直连）">离线</span>
        {/if}
        <span class="go"><Icon name={h.connected ? 'external' : 'play'} size={16} />{h.connected ? '切换窗口' : '连接'}</span>
      </button>
      <div class="info">
        <div class="name" title={h.custom_name && h.server_name && h.server_name !== h.name ? `被控端名称：${h.server_name}` : h.name}>{h.name}</div>
        <div class="meta">
          {#if isFpAddr(h.address)}
            <span class="mono addr" title="无固定 IP（通过 P2P 打洞 / 中继或自动发现局域网连接）">ID · {h.fingerprint_short || h.address.slice(3)}</span>
          {:else}
            <span class="mono addr" title={h.fingerprint_short ? `地址：${h.address} · 设备 ID：${h.fingerprint_short}` : h.address}>{h.address}</span>
          {/if}
          {#if h.connected}<span class="chip ok">连接中</span>{:else if h.paired}<span class="chip ok">已配对</span>{:else}<span class="chip warn">未配对</span>{/if}
          {#if h.settings}<span class="chip" title="这台设备使用单独的连接设置">单独设置</span>{/if}
        </div>
        <div class="meta">{h.connected ? '正在远程会话中，点击可切到该窗口' : h.paired ? `上次连接：${ago(h.last_connected)}` : '第一次连接需要配对码'}</div>
      </div>
      <div class="actions">
        {#if h.connected}
          <button class="btn primary" onclick={() => focusHost(h.address)}><Icon name="external" size={15} />切换窗口</button>
          <button class="btn" onclick={() => disconnectHost(h.address)} title="断开此连接">断开</button>
        {:else}
          <button class="btn primary" onclick={() => connect(h.address)}>连接</button>
        {/if}
        <Menu
          up
          items={[
            { label: '连接设置', icon: 'sliders', onclick: () => onsettings(h) },
            { label: '改名', icon: 'edit', onclick: () => onrename(h) },
            { label: isFpAddr(h.address) ? '设置直连 IP' : '修改直连 IP', icon: 'link', onclick: () => oneditaddr(h) },
            {
              label: isFpAddr(h.address) ? '复制设备 ID' : '复制地址',
              icon: 'copy',
              onclick: () => copy(h.fingerprint_short && isFpAddr(h.address) ? h.fingerprint_short : h.address, '已复制'),
            },
            { label: '删除', icon: 'trash', danger: true, onclick: () => ondelete(h) },
          ]}
        />
      </div>
    </div>
  {/each}
  <button class="add" onclick={onadd}>
    <Icon name="plus" size={26} />
    <span>添加设备</span>
    {#if !cs.hosts.length}<small>粘贴被控端的配对链接、输入局域网/公网 IP，或在“关于与诊断”配置自建中继后自动发现同口令设备</small>{/if}
  </button>
</div>

{#if discovered.length > 0}
  <div class="section-title disc-head">发现的在线设备（同设备簿口令）</div>
  <div class="grid">
    {#each discovered as d (d.fingerprint)}
      <div class="card dev">
        <button class="thumb" style:--h={hue(d.name)} onclick={() => connectDiscovered(d)} aria-label="配对连接 {d.name}">
          <span class="initial">{d.name.slice(0, 1).toUpperCase()}</span>
          <span class="presence on">在线</span>
          <span class="go"><Icon name="key" size={16} />配对连接</span>
        </button>
        <div class="info">
          <div class="name">{d.name}</div>
          <div class="meta">
            <span class="mono addr" title={d.fingerprint}>ID · {d.fingerprint_short}</span>
            <span class="chip">{d.platform === 'macos' ? 'macOS' : 'Windows'}</span>
          </div>
          <div class="meta">首次连接需输入该电脑的配对码，配对后永久保存在本地</div>
        </div>
        <div class="actions">
          <button class="btn primary" onclick={() => connectDiscovered(d)}>配对连接</button>
        </div>
      </div>
    {/each}
  </div>
{/if}

<style>
  .right { display: flex; gap: 8px; align-items: center; margin-left: auto; }
  .upd { margin-bottom: 16px; }
  .quick { display: flex; gap: 10px; align-items: center; padding: 8px 8px 8px 16px; margin-bottom: 18px; color: var(--text-3); }
  .quick input { flex: 1; border: 0; outline: 0; background: transparent; color: var(--text); min-width: 0; padding: 4px 0; }
  .quick input::placeholder { color: var(--text-3); }
  .active-bar { padding: 12px 14px; margin-bottom: 20px; display: flex; flex-direction: column; gap: 10px; border-color: var(--accent); background: var(--accent-soft); }
  .active-head { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; font-size: 13px; }
  .active-head .sub { color: var(--text-3); font-size: 12px; }
  .pulse { width: 8px; height: 8px; border-radius: 50%; background: #34d399; box-shadow: 0 0 8px #34d399; flex: none; }
  .active-list { display: flex; flex-wrap: wrap; gap: 8px; }
  .active-pill { display: inline-flex; align-items: center; background: var(--bg-card, rgba(255,255,255,0.06)); border: 1px solid var(--line); border-radius: 8px; overflow: hidden; }
  .active-main { border: 0; background: transparent; color: var(--text); padding: 6px 10px; display: inline-flex; align-items: center; gap: 6px; cursor: pointer; font-size: 13px; font-weight: 600; }
  .active-main:hover { color: var(--accent-text); background: rgba(255,255,255,0.05); }
  .active-path { font-size: 11.5px; font-weight: 500; color: var(--text-3); }
  .active-close { border: 0; border-left: 1px solid var(--line); background: transparent; color: var(--text-3); padding: 6px 8px; display: inline-flex; align-items: center; cursor: pointer; }
  .active-close:hover { color: #f87171; background: rgba(248, 113, 113, 0.12); }
  .dev.connected { border-color: var(--accent); }
  .grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(220px, 1fr)); gap: 14px; }
  .disc-head { margin-top: 26px; }
  .dev { padding: 12px; display: flex; flex-direction: column; gap: 12px; min-width: 0; }
  .thumb {
    height: 104px; border-radius: 8px; border: 0; cursor: pointer; position: relative; overflow: hidden;
    background: linear-gradient(135deg, hsl(var(--h) 45% 42%), hsl(calc(var(--h) + 40) 40% 22%));
    display: grid; place-items: center; color: #fff;
  }
  .presence {
    position: absolute; top: 8px; right: 8px; font-size: 11px; font-weight: 600;
    padding: 2px 7px; border-radius: 99px; background: rgba(0, 0, 0, 0.52); color: #d8dce6;
    display: inline-flex; align-items: center; gap: 5px;
  }
  .presence::before { content: ''; width: 6px; height: 6px; border-radius: 50%; background: #9ca3af; }
  .presence.on::before { background: #34d399; box-shadow: 0 0 6px #34d399; }
  .presence.live { background: rgba(16, 185, 129, 0.85); color: #fff; }
  .presence.live::before { background: #fff; box-shadow: 0 0 6px #fff; }
  .initial { font-size: 40px; font-weight: 700; opacity: 0.9; letter-spacing: 1px; }
  .go { position: absolute; inset: 0; display: flex; align-items: center; justify-content: center; gap: 6px; background: rgba(0, 0, 0, 0.45); opacity: 0; transition: opacity 0.12s; font-weight: 600; }
  .thumb:hover .go, .thumb:focus-visible .go { opacity: 1; }
  .info { min-width: 0; }
  .name { font-weight: 650; font-size: 15px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .meta { color: var(--text-3); font-size: 12.5px; display: flex; gap: 6px; align-items: center; min-width: 0; }
  .addr { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .actions { display: flex; gap: 8px; margin-top: auto; }
  .actions .primary { flex: 1; }
  .add { border: 1.5px dashed var(--line); background: transparent; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 6px; min-height: 236px; color: var(--text-3); cursor: pointer; border-radius: 12px; padding: 16px; text-align: center; }
  .add:hover { color: var(--accent-text); border-color: var(--accent); background: var(--accent-soft); }
  .add small { font-size: 12px; max-width: 200px; }
</style>
