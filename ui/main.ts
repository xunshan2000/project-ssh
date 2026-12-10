import { createApp, defineAsyncComponent } from 'vue';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import App from './App.vue';
import './style.css';

const root = getCurrentWebviewWindow().label === 'file-viewer'
  ? defineAsyncComponent(() => import('./DetachedFile.vue'))
  : App;
createApp(root).mount('#app');
