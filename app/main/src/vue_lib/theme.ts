import { ref } from 'vue';

export type Theme = 'system' | 'light' | 'dark';

export const theme = ref<Theme>('system');

const media = window.matchMedia('(prefers-color-scheme: dark)');

export function isTheme(value: unknown): value is Theme {
	return value === 'system' || value === 'light' || value === 'dark';
}

export function applyTheme(value: Theme) {
	theme.value = value;
	const dark = value === 'dark' || (value === 'system' && media.matches);
	document.documentElement.classList.toggle('dark', dark);
	document.documentElement.style.background = dark ? '#0a0a0a' : '#ffffff';
}

media.addEventListener('change', () => {
	if (theme.value === 'system') {
		applyTheme('system');
	}
});

export const availableThemes: Array<{ value: Theme, label: string }> = [
	{ value: 'system', label: 'theme.system' },
	{ value: 'light', label: 'theme.light' },
	{ value: 'dark', label: 'theme.dark' },
];
