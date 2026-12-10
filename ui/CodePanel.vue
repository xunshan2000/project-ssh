<script setup lang="ts">
import { ref, watchEffect } from 'vue';
import { EditorState, Prec, type Extension } from '@codemirror/state';
import { defaultKeymap, history, historyKeymap } from '@codemirror/commands';
import { EditorView, keymap, lineNumbers } from '@codemirror/view';
import { searchKeymap, highlightSelectionMatches } from '@codemirror/search';
import { HighlightStyle, StreamLanguage, syntaxHighlighting } from '@codemirror/language';
import { MergeView } from '@codemirror/merge';
import { tags } from '@lezer/highlight';
import { php } from '@codemirror/lang-php';
import { javascript } from '@codemirror/lang-javascript';
import { json } from '@codemirror/lang-json';
import { css } from '@codemirror/lang-css';
import { go } from '@codemirror/legacy-modes/mode/go';
import { python } from '@codemirror/legacy-modes/mode/python';
import { yaml } from '@codemirror/legacy-modes/mode/yaml';

const props = defineProps<{ filename: string; remote: string; local?: string; editable?: boolean }>();
const emit = defineEmits<{ changes: [number]; navigate: [number]; update: [string]; save: [] }>();
const host = ref<HTMLElement>();
let merge: MergeView | undefined;
let changeIndex = -1;
const syntax = syntaxHighlighting(HighlightStyle.define([
  { tag: tags.comment, color: '#65716c', fontStyle: 'italic' },
  { tag: [tags.keyword, tags.modifier, tags.bool, tags.null], color: '#7340a1' },
  { tag: [tags.string, tags.regexp], color: '#08704a' },
  { tag: [tags.number, tags.constant(tags.name)], color: '#995216' },
  { tag: [tags.function(tags.variableName), tags.tagName, tags.typeName, tags.propertyName], color: '#135bab' },
]));

function language(name: string): Extension {
  switch (name.split('.').pop()?.toLowerCase()) {
    case 'php': case 'phtml': return php();
    case 'js': case 'mjs': case 'cjs': return javascript();
    case 'jsx': return javascript({ jsx: true });
    case 'ts': return javascript({ typescript: true });
    case 'tsx': return javascript({ typescript: true, jsx: true });
    case 'json': return json();
    case 'css': return css();
    case 'go': return StreamLanguage.define(go);
    case 'py': return StreamLanguage.define(python);
    case 'yaml': case 'yml': return StreamLanguage.define(yaml);
    default: return [];
  }
}

watchEffect(onCleanup => {
  if (!host.value) return;
  const extensions = (label: string, editable = false): Extension[] => [
    EditorState.readOnly.of(!editable), EditorView.contentAttributes.of({ 'aria-label': label, 'aria-readonly': String(!editable) }),
    lineNumbers(), EditorView.lineWrapping, language(props.filename), syntax, keymap.of(searchKeymap), highlightSelectionMatches(),
    editable ? [history(), keymap.of([...defaultKeymap, ...historyKeymap]),
      Prec.highest(keymap.of([{ key: 'Mod-s', run: () => { emit('save'); return true; } }])),
      EditorView.updateListener.of(update => {
        if (update.docChanged) {
          emit('update', update.state.doc.toString());
          if (merge) { changeIndex = -1; emit('navigate', 0); emit('changes', merge.chunks.length); }
        }
      })] : [],
  ];
  changeIndex = -1;
  if (props.local === undefined) {
    const view = new EditorView({ parent: host.value, doc: props.remote, extensions: extensions('远端代码', props.editable) });
    if (props.editable) view.focus();
    onCleanup(() => view.destroy());
    return;
  }
  const view = new MergeView({ parent: host.value, a: { doc: props.local, extensions: extensions('本地代码') }, b: { doc: props.remote, extensions: extensions('远端代码', props.editable) } });
  merge = view;
  if (props.editable) view.b.focus();
  emit('changes', view.chunks.length);
  onCleanup(() => { merge = undefined; view.destroy(); });
}, { flush: 'post' });

function step(direction: number) {
  const count = merge?.chunks.length ?? 0;
  if (!merge || !count) return;
  changeIndex = (changeIndex < 0 ? direction > 0 ? 0 : count - 1 : (changeIndex + direction + count) % count);
  const position = Math.min(merge.chunks[changeIndex].fromB, merge.b.state.doc.length);
  merge.b.dispatch({ selection: { anchor: position }, effects: EditorView.scrollIntoView(position, { y: 'center' }) });
  emit('navigate', changeIndex + 1);
}
defineExpose({ step });
</script>

<template><div ref="host" class="source-editor" /></template>
