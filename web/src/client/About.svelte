<script lang="ts">
  import Icon from '../lib/Icon.svelte';
  import Seg from '../lib/Seg.svelte';
  import Switch from '../lib/Switch.svelte';
  import UpdateCard from '../lib/UpdateCard.svelte';
  import { call, errorText } from '../lib/ipc';
  import { toast } from '../lib/notify.svelte';
  import type { ClientState, RelayEntry, UpdateChannel } from './types';

  let { cs, onsaved }: { cs: ClientState; onsaved: (s: ClientState) => void } = $props();
  let report = $state('');
  let running = $state(false);
  // svelte-ignore state_referenced_locally
  let myName = $state(cs.client_name);
  let savingName = $state(false);

  // svelte-ignore state_referenced_locally
  let relays = $state<RelayEntry[]>(structuredClone($state.snapshot(cs.relays ?? [])));
  // svelte-ignore state_referenced_locally
  let discoveryKey = $state(cs.discovery_key ?? '');
  let savingRelays = $state(false);

  const relaysDirty = $derived(
    JSON.stringify(relays) !== JSON.stringify(cs.relays ?? []) ||
      discoveryKey.trim() !== (cs.discovery_key ?? '').trim(),
  );

  function addRelay() {
    relays.push({ server: '', token: '', enabled: true });
  }

  async function saveRelays() {
    savingRelays = true;
    try {
      const cleaned = relays
        .map((r) => ({ server: r.server.trim(), token: r.token.trim(), enabled: r.enabled }))
        .filter((r) => r.server.length > 0);
      const s = await call<ClientState>('set_relays', {
        relays: cleaned,
        discovery_key: discoveryKey.trim(),
      });
      onsaved(s);
      relays = structuredClone($state.snapshot(s.relays ?? []));
      discoveryKey = s.discovery_key ?? '';
      toast('中继与设备发现设置已保存', 'ok');
    } catch (e) {
      toast(errorText(e), 'error');
    } finally {
      savingRelays = false;
    }
  }

  function statusOf(server: string) {
    const t = server.trim();
    if (!t) return null;
    return (cs.relay_status ?? []).find((x) => x.server === t || x.server.startsWith(`${t}:`));
  }

  async function setCheck(on: boolean) {
    try {
      onsaved(await call<ClientState>('set_check_updates', { on }));
    } catch (e) {
      toast(errorText(e), 'error');
    }
  }

  async function setUpdateChannel(channel: UpdateChannel) {
    try {
      onsaved(await call<ClientState>('set_update_channel', { channel }));
    } catch (e) {
      toast(errorText(e), 'error');
    }
  }

  const activeChannel: UpdateChannel = $derived(
    cs.update_channel === 'beta' || cs.update_channel === 'stable'
      ? cs.update_channel
      : /-[0-9A-Za-z]/.test(cs.version)
        ? 'beta'
        : 'stable',
  );

  async function setAutostart(on: boolean) {
    try {
      onsaved(await call<ClientState>('set_autostart', { on }));
    } catch (e) {
      toast(errorText(e), 'error');
    }
  }

  async function setTray(on: boolean) {
    try {
      onsaved(await call<ClientState>('set_close_to_tray', { on }));
    } catch (e) {
      toast(errorText(e), 'error');
    }
  }

  async function setTabbedSessions(on: boolean) {
    try {
      onsaved(await call<ClientState>('set_tabbed_sessions', { on }));
    } catch (e) {
      toast(errorText(e), 'error');
    }
  }

  async function saveName(e: SubmitEvent) {
    e.preventDefault();
    savingName = true;
    try {
      const s = await call<ClientState>('set_client_name', { name: myName.trim() });
      onsaved(s);
      myName = s.client_name;
      toast('已保存，下次连接时被控端显示新名称', 'ok');
    } catch (e) {
      toast(errorText(e), 'error');
    } finally {
      savingName = false;
    }
  }

  async function diag() {
    running = true;
    try {
      report = await call<string>('diag');
    } catch (e) {
      toast(errorText(e), 'error');
    } finally {
      running = false;
    }
  }
</script>

<div class="head"><h2>关于与诊断</h2></div>

<div class="set">
  <div class="card group">
    <h3>本机</h3>
    <div class="field"><div class="text"><b>NyaRemoteControl</b><span>版本 {cs.version}</span></div></div>
    <div class="field">
      <div class="text"><b>本机名称</b><span>被控端的“已配对客户端”和连接记录里显示这个名字。留空则用计算机名 {cs.computer_name}</span></div>
      <form class="ctl" onsubmit={saveName}>
        <input class="input" bind:value={myName} placeholder={cs.computer_name} maxlength="64" aria-label="本机名称" />
        <button class="btn" type="submit" disabled={savingName || myName.trim() === cs.client_name}>保存</button>
      </form>
    </div>
    <div class="field"><div class="text"><b>硬件解码</b><span>{cs.decode}</span></div></div>
  </div>

  <div class="card group">
    <h3>P2P 打洞与自建中继节点（nya-relay）</h3>
    <p class="hint">
      可添加 1 个或多个自建节点防止单点故障。平时优先局域网直连或 UDP 打洞 P2P（不走服务器带宽），仅打洞不通时自动选最低延迟节点加密盲转。默认同步给本机被控服务。
    </p>
    {#each relays as r, i (i)}
      {@const st = statusOf(r.server)}
      <div class="field relay-row">
        <div class="relay-inputs">
          <input class="input sm" bind:value={r.server} placeholder="服务器地址（如 relay.example.com:47110）" spellcheck="false" aria-label="中继服务器地址" />
          <input class="input sm" type="password" bind:value={r.token} placeholder="访问密钥 (relay_token)" spellcheck="false" aria-label="中继访问密钥" />
          {#if st}
            <span class="chip {st.state === 'online' ? 'ok' : st.state === 'auth_error' ? 'err' : 'warn'}">{st.message}</span>
          {/if}
        </div>
        <div class="ctl">
          <Switch bind:checked={r.enabled} label="启用节点" />
          <button class="btn ghost icon" title="移除节点" aria-label="移除节点" onclick={() => relays.splice(i, 1)}><Icon name="x" /></button>
        </div>
      </div>
    {:else}
      <div class="field"><div class="text"><span>未配置中继节点（当前仅使用局域网 / 公网 IP 直连模式）</span></div></div>
    {/each}
    <div class="field">
      <div class="text">
        <b>个人设备簿口令（可选，零知识端到端加密）</b>
        <span>与中继密钥独立：仅填写了相同口令的设备能在“设备”页自动看到彼此在线（服务端仅存密文，关机 90 秒自动消失，首次控制仍需配对码）。留空则完全隐身</span>
      </div>
      <input class="input addr-key" type="password" bind:value={discoveryKey} placeholder="留空 = 不广播本机在线列表" spellcheck="false" aria-label="个人设备簿口令" />
    </div>
    <div class="field">
      <button class="btn" type="button" onclick={addRelay}><Icon name="plus" size={16} />添加中继节点</button>
      <div class="ctl">
        <button class="btn primary" type="button" onclick={saveRelays} disabled={savingRelays || !relaysDirty}>
          {savingRelays ? '保存并检测中…' : '保存中继设置'}
        </button>
      </div>
    </div>
  </div>

  <UpdateCard
    info={cs.update}
    current={cs.version}
    channel={activeChannel}
    onchannel={setUpdateChannel}
    note={cs.platform === 'macos'
      ? '下载校验后自动在后台静默挂载 DMG 替换应用并重新打开（无需手动拖拽）；正在进行的远程连接会断开，已开启本机远程控制时后台服务会自动重启。'
      : '下载后会请求一次管理员权限，然后程序关闭、安装并自动重新打开；正在进行的远程连接会断开，开启了远程控制时服务会重启约 1 分钟。'}
    oncheck={() => call('update_check').catch((e) => toast(errorText(e), 'error'))}
    oninstall={() => call('update_apply').catch((e) => toast(errorText(e), 'error'))}
  />
  <div class="card group">
    <div class="field">
      <div class="text"><b>启动时检查新版本</b><span>从 GitHub 查看是否有新版本；是否安装由你决定</span></div>
      <Switch bind:checked={() => cs.check_updates, (v) => setCheck(v)} label="启动时检查新版本" />
    </div>
    <div class="field">
      <div class="text">
        <b>多台设备同时连接的窗口方式</b>
        <span>{cs.platform === 'macos' ? '独立多窗口可跨屏并排（仍可随时通过“窗口 → 合并所有窗口”使用原生标签页）；选“合并为标签页”则新连接自动并入同一远程窗口标签栏' : '独立多窗口可跨屏并排；选“合并为标签页”则在同一个远程窗口内通过标签切换多台设备（连接中也可随时拆分/合并）'}</span>
      </div>
      <Seg
        bind:value={() => cs.tabbed_sessions ?? false, (v) => setTabbedSessions(v)}
        label="多台设备同时连接的窗口方式"
        options={[
          { value: false, label: '独立多窗口' },
          { value: true, label: '合并为标签页' },
        ]}
      />
    </div>
    <div class="field">
      <div class="text"><b>关闭窗口时最小化到托盘</b><span>程序在后台继续运行（远程会话、远程控制本机不受影响）；点托盘图标打开，右键“退出”才真正关闭</span></div>
      <Switch bind:checked={() => cs.close_to_tray, (v) => setTray(v)} label="关闭窗口时最小化到托盘" />
    </div>
    <div class="field">
      <div class="text"><b>开机自动启动</b><span>{cs.platform === 'macos' ? '登录 macOS 后在菜单栏运行，不打开窗口' : '登录 Windows 后在托盘运行，不打开窗口。和“远程控制本机”的服务无关：服务随电脑启动，不需要登录'}</span></div>
      <Switch bind:checked={() => cs.autostart, (v) => setAutostart(v)} label="开机自动启动" />
    </div>
  </div>

  <div class="card group">
    <h3>诊断</h3>
    <div class="field">
      <div class="text"><b>检测本机显卡、硬件解码和声音输出</b><span>连接有问题时，把结果和日志一起发给开发者</span></div>
      <div class="ctl">
        <button class="btn" onclick={() => call('open_logs')}><Icon name="folder" size={16} />打开日志目录</button>
        <button class="btn primary" onclick={diag} disabled={running}><Icon name="activity" size={16} />{running ? '检测中…' : '运行诊断'}</button>
      </div>
    </div>
    {#if report}
      <div class="report">
        <button class="btn sm copy" onclick={() => navigator.clipboard.writeText(report).then(() => toast('已复制', 'ok'))}><Icon name="copy" size={14} />复制</button>
        <pre class="log">{report}</pre>
      </div>
    {/if}
  </div>
</div>

<style>
  .hint { color: var(--text-3); font-size: 12.5px; margin: -4px 18px 8px; }
  .relay-row { gap: 12px; align-items: center; }
  .relay-inputs { display: flex; flex-wrap: wrap; gap: 8px; align-items: center; flex: 1; min-width: 0; }
  .relay-inputs .input { flex: 1; min-width: 190px; }
  .addr-key { width: 240px; }
  .report { position: relative; border-top: 1px solid var(--line); max-height: 360px; overflow: auto; }
  .copy { position: sticky; float: right; top: 8px; margin: 8px 12px 0 0; }
</style>
