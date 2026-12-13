import { ref } from 'vue';
import en from './locales/en';
import ptBR from './locales/ptBR';

export type Locale = 'en' | 'pt-BR';

export const locale = ref<Locale>('en');

const dictionaries: Record<Locale, Record<string, string>> = {
	'en': en,
	'pt-BR': ptBR,
};

export const availableLocales: Array<{ value: Locale, label: string }> = [
	{ value: 'en', label: 'English' },
	{ value: 'pt-BR', label: 'Português (Brasil)' },
];

export function t(key: string, vars?: Record<string, string | number>): string {
	let text = dictionaries[locale.value][key] ?? dictionaries.en[key] ?? key;
	if (vars) {
		for (const [name, value] of Object.entries(vars)) {
			text = text.replaceAll(`{${name}}`, String(value));
		}
	}
	return text;
}

export function detectLocale(): Locale {
	return (navigator.language ?? 'en').toLowerCase().startsWith('pt') ? 'pt-BR' : 'en';
}

export function isLocale(value: unknown): value is Locale {
	return value === 'en' || value === 'pt-BR';
}
