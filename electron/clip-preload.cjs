'use strict';

const { contextBridge, ipcRenderer } = require('electron');

function on(channel, callback) {
  const handler = (_event, data) => callback(data);
  ipcRenderer.on(channel, handler);
  return () => ipcRenderer.removeListener(channel, handler);
}

contextBridge.exposeInMainWorld('o11a1Clip', {
  source: (playerId) => ipcRenderer.invoke('clip:source', playerId),
  start: (payload) => ipcRenderer.invoke('clip:start', payload),
  cancel: () => ipcRenderer.invoke('clip:cancel'),
  close: () => ipcRenderer.invoke('clip:close'),
  reveal: (filePath) => ipcRenderer.invoke('clip:reveal', filePath),
  onProgress: (callback) => on('clip:progress', callback),
});
