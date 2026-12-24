'use strict'

;(function () {
  if (!window.__TAURI__ || window.api) return
  const { invoke } = window.__TAURI__.core
  const { listen } = window.__TAURI__.event

  window.api = {
    pickFolder: () => invoke('pick_folder'),
    pickOutDir: () => invoke('pick_out_dir'),
    scan: root => invoke('scan', { root }),
    detect: () => invoke('detect'),
    probe: files => invoke('probe', { files }),
    exportClip: opts => invoke('export_clip_cmd', { opts }),
    saveSnapshot: ({ dataUrl, outDir, filename }) => invoke('save_snapshot', {
      dataUrl,
      outDir: outDir || null,
      filename: filename || null,
    }),
    telemetry: file => invoke('read_telemetry_cmd', { file }),
    cancelExport: () => invoke('cancel_export_cmd'),
    showItem: path => invoke('show_item', { path }),
    openMap: url => invoke('open_map', { url }),
    openUrl: url => invoke('open_url', { url }),
    getVersion: () => invoke('get_app_version'),
    pathForFile: file => (typeof file === 'string' ? file : (file?.path || '')),
    checkUpdate: () => invoke('check_update'),
    installUpdate: info => invoke('install_update', { info: info || null }),
    onUpdateProgress: cb => listen('update-progress', e => cb(e.payload)),
    onExportProgress: cb => listen('export-progress', e => cb(e.payload)),
    getStartupFolder: () => invoke('get_startup_folder'),
  }

  // Native Tauri drag-and-drop bridge
  listen('tauri://drag-enter', () => document.body.classList.add('dragover'))
  listen('tauri://drag-leave', () => document.body.classList.remove('dragover'))
  listen('tauri://drag-drop', (e) => {
    document.body.classList.remove('dragover')
    const p = e.payload?.paths?.[0]
    if (p && typeof window.onNativeDrop === 'function') window.onNativeDrop(p)
  })
})()
