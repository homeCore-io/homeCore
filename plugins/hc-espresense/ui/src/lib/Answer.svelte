<!-- An action's answer, kept in view: it may come from a card far down the screen. -->
<script>
	let { p } = $props();
</script>

{#if p.problem || p.said}
	<div class="answer">
		{#if p.problem}
			<div class="hc-notice bad" role="alert">
				<span class="hc-notice-text">{p.problem}</span>
				<button class="hc-btn small" onclick={() => (p.problem = '')}>Dismiss</button>
			</div>
		{/if}
		{#if p.said}<div class="hc-notice" role="status"><span class="hc-notice-text">{p.said}</span></div>{/if}
	</div>
{/if}
