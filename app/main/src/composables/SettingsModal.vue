<script setup lang="ts">
import { utils } from '../vue_lib';
import { PropType } from 'vue';
import { TauriVM } from '../vue_lib/helper/ParamsHelper';
import { availableLocales, t } from '../vue_lib/i18n';
import { availableThemes } from '../vue_lib/theme';

const props = defineProps({
	vm: {
		type: Object as PropType<TauriVM>,
		required: true
	}
});

const emit = defineEmits(['close']);

function openDownloadPicker() {
	props.vm.dialogOpen({
		title: t('settings.destination'),
		directory: true,
		multiple: false,
	}).then(async (el) => {
		if (el === null) {
			return;
		}

		await utils.setDownloadPath(props.vm, el as string);
	});
}
</script>

<template>
	<div v-if="vm.settingsOpen" class="absolute z-10 w-full h-full flex justify-center items-center bg-black bg-opacity-25">
		<div class="bg-white dark:bg-neutral-900 dark:text-neutral-100 dark:border dark:border-neutral-700 rounded-xl shadow-xl p-4 w-[24rem]">
			<div class="flex flex-row justify-between items-center">
				<h3 class="font-medium text-xl">
					{{ t('settings.title') }}
				</h3>
				<div class="btn px-3 rounded-xl active:scale-95 transition duration-150 ease-in-out" @click="emit('close')">
					{{ t('settings.close') }}
				</div>
			</div>
			<div class="py-4 flex flex-col">
				<div class="form-control hover:bg-gray-500 hover:bg-opacity-10 rounded-xl p-3">
					<label class="cursor-pointer flex flex-row justify-between items-center" @click="utils.setAutoStart(vm, !vm.autostart)">
						<span class="label-text">{{ t('settings.autostart') }}</span>
						<input type="checkbox" :checked="vm.autostart" class="checkbox focus:outline-none">
					</label>
				</div>
				<div class="form-control hover:bg-gray-500 hover:bg-opacity-10 rounded-xl p-3">
					<label class="cursor-pointer flex flex-row justify-between items-center" @click="utils.setRealClose(vm, !vm.realclose)">
						<span class="label-text">{{ t('settings.realclose') }}</span>
						<input type="checkbox" :checked="!vm.realclose" class="checkbox focus:outline-none">
					</label>
				</div>
				<div class="form-control hover:bg-gray-500 hover:bg-opacity-10 rounded-xl p-3">
					<label class="cursor-pointer flex flex-row justify-between items-center" @click="utils.setStartMinimized(vm, !vm.startminimized)">
						<span class="label-text">{{ t('settings.startminimized') }}</span>
						<input type="checkbox" :checked="vm.startminimized" class="checkbox focus:outline-none">
					</label>
				</div>
				<div class="form-control hover:bg-gray-500 hover:bg-opacity-10 rounded-xl p-3">
					<label class="flex flex-col items-start">
						<span class="label-text">{{ t('settings.port') }}</span>
						<input type="number" min="0" max="65535" class="mt-1 bg-transparent border border-gray-400 dark:border-gray-500 rounded-lg px-2 py-1 text-sm w-28" :value="vm.port" @change="utils.setPort(vm, Number(($event.target as HTMLInputElement).value))">
						<span class="text-xs mt-1 opacity-70">{{ t('settings.portHint') }}</span>
					</label>
				</div>
				<div class="form-control hover:bg-gray-500 hover:bg-opacity-10 rounded-xl p-3">
					<label class="flex flex-row justify-between items-center">
						<span class="label-text">{{ t('settings.theme') }}</span>
						<select class="bg-transparent border border-gray-400 dark:border-gray-500 rounded-lg px-2 py-1 text-sm" :value="vm.theme" @change="utils.setTheme(vm, ($event.target as HTMLSelectElement).value)">
							<option v-for="th in availableThemes" :key="th.value" :value="th.value">{{ t(th.label) }}</option>
						</select>
					</label>
				</div>
				<div class="form-control hover:bg-gray-500 hover:bg-opacity-10 rounded-xl p-3">
					<label class="flex flex-row justify-between items-center">
						<span class="label-text">{{ t('settings.language') }}</span>
						<select class="bg-transparent border border-gray-400 rounded-lg px-2 py-1 text-sm" :value="vm.language" @change="utils.setLanguage(vm, ($event.target as HTMLSelectElement).value)">
							<option v-for="lang in availableLocales" :key="lang.value" :value="lang.value">{{ lang.label }}</option>
						</select>
					</label>
				</div>
				<div class="form-control hover:bg-gray-500 hover:bg-opacity-10 rounded-xl p-3">
					<label class="cursor-pointer flex flex-col items-start" @click="openDownloadPicker()">
						<span class="">{{ t('settings.downloadFolder') }}</span>
						<span class="overflow-hidden whitespace-nowrap text-ellipsis text-xs max-w-80">
							> {{ vm.downloadPath ?? t('settings.downloadFolderDefault') }}
						</span>
					</label>
				</div>
			</div>
		</div>
	</div>
</template>