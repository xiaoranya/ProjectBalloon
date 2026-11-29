<template>
  <div ref="host" class="code-editor" :style="{ height }" />
</template>

<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref, watch } from 'vue';
import * as monaco from 'monaco-editor/editor/editor.api';
import 'monaco-editor/languages/definitions/cpp/register';
import 'monaco-editor/languages/definitions/java/register';
import 'monaco-editor/languages/definitions/go/register';
import 'monaco-editor/languages/definitions/rust/register';
import 'monaco-editor/languages/definitions/python/register';
import 'monaco-editor/languages/definitions/markdown/register';
import 'monaco-editor/editor/contrib/suggest/browser/suggestController.js';
import editorWorker from 'monaco-editor/editor/editor.worker.js?worker';
import { registerCompletionProviders } from './monacoCompletion';

// The JSON language service and its worker only load when an editor is
// actually created for JSON (the team-import preview); every other language
// runs on the base editor worker. Shipping both unconditionally put ~1.5 MB
// behind every code editor (P3-084).
type WorkerFactory = () => Worker;
let jsonWorkerFactory: WorkerFactory | null = null;
let jsonLanguageLoading: Promise<void> | null = null;

async function ensureJsonLanguage(): Promise<void> {
  if (jsonWorkerFactory) return;
  jsonLanguageLoading ??= (async () => {
    const [, workerModule] = await Promise.all([
      import('monaco-editor/language/json/monaco.contribution.js'),
      import('monaco-editor/language/json/json.worker.js?worker'),
    ]);
    jsonWorkerFactory = () => new workerModule.default();
    jsonLanguageLoading = null;
  })();
  await jsonLanguageLoading;
}

self.MonacoEnvironment = {
  getWorker(_moduleId: string, label: string): Worker {
    if (label === 'json' && jsonWorkerFactory) return jsonWorkerFactory();
    return new editorWorker();
  },
};

const props = withDefaults(
  defineProps<{
    modelValue: string;
    language?: string;
    readonly?: boolean;
    height?: string;
    placeholder?: string;
  }>(),
  { language: 'cpp', readonly: false, height: '360px', placeholder: '' },
);
const emit = defineEmits<{ (event: 'update:modelValue', value: string): void }>();

const host = ref<HTMLElement | null>(null);
let editor: monaco.editor.IStandaloneCodeEditor | null = null;
// Guards against echoing programmatic setValue() calls back to v-model.
let applyingModelValue = false;

function languageId(language: string): string {
  if (language === 'c' || language === 'cpp') return language;
  if (language === 'java') return 'java';
  if (language === 'go') return 'go';
  if (language === 'rust') return 'rust';
  if (language === 'python') return 'python';
  if (language === 'markdown') return 'markdown';
  if (language === 'json') return 'json';
  return 'cpp';
}

onMounted(async () => {
  if (!host.value) return;
  registerCompletionProviders();
  if (languageId(props.language) === 'json') {
    await ensureJsonLanguage();
  }
  editor = monaco.editor.create(host.value, {
    value: props.modelValue,
    language: languageId(props.language),
    readOnly: props.readonly,
    automaticLayout: true,
    minimap: { enabled: false },
    fontSize: 13,
    lineHeight: 20,
    tabSize: 4,
    insertSpaces: true,
    scrollBeyondLastLine: false,
    renderLineHighlight: 'line',
    roundedSelection: false,
    folding: true,
    glyphMargin: false,
    wordWrap: 'off',
    placeholder: props.placeholder || undefined,
    theme: 'vs',
  });
  // Emit immediately on every content change so a submit fired right after
  // typing always sees the latest keystrokes (no debounce window).
  editor.onDidChangeModelContent(() => {
    if (applyingModelValue) return;
    emit('update:modelValue', editor?.getValue() ?? '');
  });
});

watch(
  () => props.modelValue,
  (value) => {
    if (!editor || editor.getValue() === value) return;
    applyingModelValue = true;
    try {
      editor.setValue(value);
    } finally {
      applyingModelValue = false;
    }
  },
);

watch(
  () => props.language,
  async (language) => {
    if (languageId(language) === 'json') await ensureJsonLanguage();
    const model = editor?.getModel();
    if (model) monaco.editor.setModelLanguage(model, languageId(language));
  },
);

watch(
  () => props.readonly,
  (readonly) => editor?.updateOptions({ readOnly: readonly }),
);

onBeforeUnmount(() => {
  editor?.dispose();
  editor = null;
});

defineExpose({ getEditor: () => editor });
</script>

<style scoped>
.code-editor {
  width: 100%;
  border: 1px solid var(--border);
}
</style>
