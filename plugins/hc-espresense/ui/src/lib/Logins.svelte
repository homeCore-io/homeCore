<!-- Set up a node (admins): the steps, making the login a node signs in to
     homeCore's broker with, and the logins there are. -->
<script>
	import { ago, loginUser } from './espresense.js';

	let { p: plugin, hc } = $props();
	const admin = $derived(plugin.admin);
	const status = $derived(plugin.status);
	const now = $derived(plugin.now);

	// Node logins (admins).
	let logins = $state([]);
	let loginsError = $state('');
	let brokerAsks = $state(null);
	async function readLogins() {
		if (!admin) return;
		try {
			const r = await hc.fetch('/mqtt/logins?profile=espresense');
			if (!r.ok) throw new Error(`HTTP ${r.status}`);
			const body = await r.json();
			logins = body.logins ?? [];
			brokerAsks = body.broker_asks ?? null;
			loginsError = '';
		} catch (e) {
			loginsError = `The node logins couldn’t be read (${e?.message || 'it failed'}).`;
		}
	}
	$effect(() => {
		if (hc && admin) void readLogins();
	});
	let newLoginRoom = $state('');
	let made = $state(null);
	// Which of the made login's values was just copied, for a moment.
	let copied = $state('');
	async function copy(what, text) {
		try {
			// The clipboard API needs https; homeCore is often plain http on
			// the home network, where only the older copy command works.
			if (navigator.clipboard && window.isSecureContext) await navigator.clipboard.writeText(text);
			else {
				const area = document.createElement('textarea');
				area.value = text;
				area.setAttribute('readonly', '');
				area.style.position = 'fixed';
				area.style.opacity = '0';
				document.body.appendChild(area);
				area.select();
				const ok = document.execCommand('copy');
				area.remove();
				if (!ok) throw new Error('refused');
			}
			copied = what;
			setTimeout(() => {
				if (copied === what) copied = '';
			}, 2000);
		} catch {
			plugin.problem = 'The browser wouldn’t copy it. Select the text and copy it instead.';
		}
	}
	async function makeLogin() {
		const user = loginUser(newLoginRoom);
		if (!user) return;
		plugin.problem = '';
		try {
			const r = await hc.fetch('/mqtt/logins', {
				method: 'POST',
				headers: { 'content-type': 'application/json' },
				body: JSON.stringify({ profile: 'espresense', user, label: `ESPresense node, ${newLoginRoom.trim()}` })
			});
			const body = await r.json().catch(() => ({}));
			if (!r.ok) throw new Error(body.error || `HTTP ${r.status}`);
			made = body;
			newLoginRoom = '';
			await readLogins();
		} catch (e) {
			plugin.problem = `The login couldn’t be made: ${e?.message || 'it failed'}`;
		}
	}
	async function removeLogin(user) {
		const ok = await hc.ui.confirm({
			title: `Remove ${user}?`,
			body: 'A node signing in with it is turned away from then on.',
			go: 'Remove',
			danger: true
		});
		if (!ok) return;
		try {
			const r = await hc.fetch(`/mqtt/logins/${encodeURIComponent(user)}`, { method: 'DELETE' });
			if (!r.ok) plugin.problem = `It couldn’t be removed (HTTP ${r.status}).`;
		} catch (e) {
			plugin.problem = `It couldn’t be removed (${e?.message || 'homeCore didn’t answer'}).`;
		}
		await readLogins();
	}
	const brokerHost = $derived(typeof location !== 'undefined' ? location.hostname : '');
</script>

{#if admin}
	<section class="hc-panel">
		<div class="hc-panel-head">
			<h2>Set up a node</h2>
			<span class="hc-small">
			Each node signs in to homeCore’s broker with a login of its own.
			<a href="https://homecore.io/docs/plugins/espresense#install-and-set-up" target="_blank" rel="noopener noreferrer">How to set up a node</a>
		</span>
		</div>
		<div class="hc-panel-body howto">
			<ol class="steps">
				<li><strong>Flash ESPresense</strong> onto an ESP32 from espresense.com, join it to your Wi-Fi, and open its page.</li>
				<li><strong>Make a login</strong> below for the room it is in. Each node gets its own.</li>
				<li>
					<strong>On the node’s page,</strong> under MQTT give server <code>{brokerHost}</code>, port <code>{status?.broker_port ?? 1883}</code>
					and the login; under Room, the room. There is no topic to set, as ESPresense always uses its own. Turn off Home Assistant
					discovery: homeCore doesn’t read it.
				</li>
			</ol>
			{#if brokerAsks === false}
				<div class="hc-notice"><span class="hc-notice-text">homeCore’s broker doesn’t ask for logins yet, so a node signs in without one.</span></div>
			{/if}
			{#if loginsError}<div class="hc-notice bad" role="alert"><span class="hc-notice-text">{loginsError}</span></div>{/if}
			{#if made}
				<div class="made" role="status">
					<p>Login made. Enter these under MQTT on the node’s page. <strong>The password is shown only this once.</strong></p>
					<dl class="creds">
						{#each [['server', 'Server', brokerHost], ['port', 'Port', String(status?.broker_port ?? 1883)], ['user', 'Username', made.user], ['password', 'Password', made.password]] as [key, label, value] (key)}
							<dt>{label}</dt>
							<dd>
								<code class="value">{value}</code>
								<button class="hc-btn small" aria-label="Copy the {label.toLowerCase()}" onclick={() => copy(key, value)}>{copied === key ? 'Copied' : 'Copy'}</button>
							</dd>
						{/each}
					</dl>
					<p class="hc-small">These are the server and port this page and the plugin use. A node on another network may need different ones.</p>
					<div class="acts"><button class="hc-btn" onclick={() => (made = null)}>Done, I’ve entered it</button></div>
				</div>
			{/if}
			<div class="form-row">
				<label class="hc-field"><span class="hc-label">Room the node is in</span><input bind:value={newLoginRoom} placeholder="Office" /></label>
				<button class="hc-btn go" disabled={!loginUser(newLoginRoom)} onclick={makeLogin}>Make a login</button>
				{#if loginUser(newLoginRoom)}<code class="hc-small">{loginUser(newLoginRoom)}</code>{/if}
			</div>
		</div>
		{#if logins.length}
			<ul class="hc-list logins">
				{#each logins as l (l.user)}
					<li class="hc-item">
						<span class="hc-item-icon" aria-hidden="true">
							<svg viewBox="0 0 16 16"><circle cx="5" cy="8" r="3" /><path d="M8 8h6M12 8v2.5M14 8v2" /></svg>
						</span>
						<span class="hc-item-body"><code>{l.user}</code><span class="hc-small">{l.label}</span></span>
						<span class="hc-small when-col">{l.last_login ? `Signed in ${ago(l.last_login, now)}` : 'Not since homeCore started'}</span>
						<button class="hc-btn small danger" aria-label={`Remove ${l.user}`} onclick={() => removeLogin(l.user)}>Remove</button>
					</li>
				{/each}
			</ul>
		{/if}
	</section>
{/if}

<style>
	.made {
		display: grid;
		gap: var(--space-3);
		padding: var(--space-4);
		border-radius: var(--r-m);
		border: 1px solid var(--state-good);
		background: var(--state-good-bg);
	}
	.creds {
		display: grid;
		grid-template-columns: max-content 1fr;
		gap: var(--space-2) var(--space-4);
		align-items: center;
		margin: 0;
	}
	.creds dt {
		font-weight: 600;
	}
	.creds dd {
		display: flex;
		gap: var(--space-2);
		align-items: center;
		margin: 0;
		min-width: 0;
	}
	.creds .value {
		flex: 1;
		min-width: 0;
		padding: var(--space-2) var(--space-3);
		border: 1px solid var(--line-strong);
		border-radius: var(--r-s);
		background: var(--surface);
		-webkit-user-select: all;
		user-select: all;
		overflow-wrap: anywhere;
	}
	.logins {
		border-top: 1px solid var(--line);
	}
	.logins .hc-item-body {
		display: grid;
	}
	.logins svg {
		width: 18px;
		height: 18px;
		fill: none;
		stroke: currentColor;
		stroke-width: 1.5;
		stroke-linecap: round;
	}
	.when-col {
		font-size: var(--text-small);
		color: var(--ink-muted);
		white-space: nowrap;
	}
</style>
