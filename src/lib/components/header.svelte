<script lang="ts">
	import { buttonVariants } from "$lib/components/ui/button";
	import SunIcon from "@lucide/svelte/icons/sun";
	import MoonIcon from "@lucide/svelte/icons/moon";
	import * as DropdownMenu from "$lib/components/ui/dropdown-menu";

	import { resetMode, setMode } from "mode-watcher";
</script>

<header class="border-b bg-card">
	<div class="container mx-auto px-4 py-4 max-w-5xl">
		<div class="flex items-center justify-between">
			<div class="flex items-center space-x-3">
				<div
					class="w-10 h-10 bg-primary rounded-lg flex items-center justify-center"
				>
					<svg
						xmlns="http://www.w3.org/2000/svg"
						class="h-6 w-6 text-primary-foreground"
						viewBox="0 0 20 20"
						fill="currentColor"
					>
						<path
							fill-rule="evenodd"
							d="M2.166 4.999A11.954 11.954 0 0010 1.944 11.954 11.954 0 0017.834 5c.11.65.166 1.32.166 2.001 0 5.225-3.34 9.67-8 11.317C5.34 16.67 2 12.225 2 7c0-.682.057-1.35.166-2.001zm11.541 3.708a1 1 0 00-1.414-1.414L9 10.586 7.707 9.293a1 1 0 00-1.414 1.414l2 2a1 1 0 001.414 0l4-4z"
							clip-rule="evenodd"
						/>
					</svg>
				</div>
				<div>
					<h1 class="text-xl font-bold">Klaro</h1>
					<p class="text-sm text-muted-foreground">
						Privacy-focused data scrubber
					</p>
				</div>
			</div>
			<DropdownMenu.Root>
				<DropdownMenu.Trigger
					class={buttonVariants({ variant: "outline", size: "icon" })}
				>
					<SunIcon
						class="h-[1.2rem] w-[1.2rem] scale-100 rotate-0 !transition-all dark:scale-0 dark:-rotate-90"
					/>
					<MoonIcon
						class="absolute h-[1.2rem] w-[1.2rem] scale-0 rotate-90 !transition-all dark:scale-100 dark:rotate-0"
					/>
					<span class="sr-only">Toggle theme</span>
				</DropdownMenu.Trigger>
				<DropdownMenu.Content align="end">
					<DropdownMenu.Item onclick={() => setMode("light")}
						>Light</DropdownMenu.Item
					>
					<DropdownMenu.Item onclick={() => setMode("dark")}
						>Dark</DropdownMenu.Item
					>
					<DropdownMenu.Item onclick={() => resetMode()}
						>System</DropdownMenu.Item
					>
				</DropdownMenu.Content>
			</DropdownMenu.Root>
		</div>
	</div>
</header>
