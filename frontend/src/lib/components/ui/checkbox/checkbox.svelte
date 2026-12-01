<script lang="ts">
	import { Checkbox as CheckboxPrimitive } from "bits-ui";
	import CheckIcon from '@lucide/svelte/icons/check';
	import MinusIcon from '@lucide/svelte/icons/minus';
	import { cn, type WithoutChildrenOrChild } from "$lib/utils.js";

	let {
		ref = $bindable(null),
		checked = $bindable(false),
		indeterminate = $bindable(false),
		class: className,
		onclick,
		...restProps
	}: WithoutChildrenOrChild<CheckboxPrimitive.RootProps> = $props();

	// The confirmation gesture is a one-shot on a *user* check, not a state
	// style: a box that renders already-checked (a saved preference, a
	// pre-filled form) must not play it on mount. The flag is set by the click
	// that turns the box ON and cleared on the next frame, so `base.css` can key
	// one animation on `data-check-pop` — revertible by the flag alone, with no
	// animationend bookkeeping.
	let pop = $state(false);
	let popTimer: ReturnType<typeof setTimeout> | undefined;

	function handleClick(event: MouseEvent & { currentTarget: EventTarget & HTMLButtonElement }) {
		// bits-ui toggles the box itself, so read the future state from the DOM.
		const next = event.currentTarget.getAttribute('aria-checked') !== 'true';
		onclick?.(event);
		if (next) {
			pop = true;
			// Held for the gesture's own duration (--hv-transition-base, 200 ms)
			// and then withdrawn: dropping the attribute cancels the CSS animation,
			// so it must outlive the keyframes, not the frame.
			clearTimeout(popTimer);
			popTimer = setTimeout(() => (pop = false), 240);
		}
	}

	$effect(() => () => clearTimeout(popTimer));
</script>

<CheckboxPrimitive.Root
	bind:ref
	data-slot="checkbox"
	data-check-pop={pop ? '' : undefined}
	class={cn(
		"border-input data-checked:bg-primary data-checked:text-primary-foreground data-checked:border-primary aria-invalid:aria-checked:border-primary aria-invalid:border-destructive focus-visible:border-ring focus-visible:ring-ring/50 aria-invalid:ring-destructive/20 flex size-4 items-center justify-center rounded-sm border shadow-xs transition-shadow group-has-disabled/field:opacity-50 focus-visible:ring-3 aria-invalid:ring-3 group-has-[:focus-visible]/field-label:ring-0 group-has-[:focus-visible]/field-label:not-data-checked:border-input group-has-[:focus-visible]/field-label:data-checked:border-primary peer relative shrink-0 outline-none after:absolute after:-inset-x-3 after:-inset-y-2 disabled:cursor-not-allowed disabled:opacity-50",
		className
	)}
	bind:checked
	bind:indeterminate
	onclick={handleClick}
	{...restProps}
>
	{#snippet children({ checked, indeterminate })}
		<div
			data-slot="checkbox-indicator"
			class="[&>svg]:size-3.5 grid place-content-center text-current transition-none"
		>
			{#if checked}
				<CheckIcon />
			{:else if indeterminate}
				<MinusIcon />
			{/if}
		</div>
	{/snippet}
</CheckboxPrimitive.Root>
