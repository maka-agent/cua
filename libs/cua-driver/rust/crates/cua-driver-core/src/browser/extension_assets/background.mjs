// SPDX-License-Identifier: MIT

import { ChunkReassembler, splitOutgoing } from './chunking.mjs';

export const NATIVE_HOST_NAME = 'org.apache.maka.browser_connector';
const DEBUGGER_VERSION = '1.3';
const MAKA_GROUP_TITLE = 'Maka';

function errMessage(error) {
  if (error instanceof Error) return error.message;
  return String(error ?? 'unknown error');
}

function serializeTab(tab, groupTitles) {
  const groupTitle =
    typeof tab.groupId === 'number' && tab.groupId >= 0
      ? groupTitles.get(tab.groupId) ?? null
      : null;
  return {
    id: tab.id,
    windowId: tab.windowId ?? null,
    url: tab.url || tab.pendingUrl || '',
    title: tab.title ?? null,
    active: Boolean(tab.active),
    pinned: Boolean(tab.pinned),
    groupTitle,
  };
}

function serializeDownload(item) {
  return {
    id: item.id,
    url: item.url ?? null,
    finalUrl: item.finalUrl ?? null,
    filename: item.filename ?? null,
    mime: item.mime ?? null,
    state: item.state ?? null,
    error: item.error ?? null,
    totalBytes: typeof item.totalBytes === 'number' ? item.totalBytes : null,
    bytesReceived: typeof item.bytesReceived === 'number' ? item.bytesReceived : null,
    startTime: item.startTime ?? null,
    endTime: item.endTime ?? null,
  };
}

export function createConnector(api = globalThis.chrome) {
  let port = null;
  const attachedTabs = new Set();
  const reassembler = new ChunkReassembler();

  function setBadge(connected) {
    try {
      if (!api?.action) return;
      api.action.setBadgeText({ text: connected ? 'ON' : '' });
      if (connected && api.action.setBadgeBackgroundColor) {
        api.action.setBadgeBackgroundColor({ color: '#16a34a' });
      }
    } catch {
      // Badge is cosmetic only.
    }
  }

  function post(message) {
    if (!port) return;
    try {
      for (const frame of splitOutgoing(message)) {
        port.postMessage(frame);
      }
    } catch {
      // Port closed between check and post; onDisconnect handles cleanup.
    }
  }

  function sendEvent(event, payload) {
    post({ type: 'event', event, payload });
  }

  async function queryGroupTitles() {
    const map = new Map();
    if (!api.tabGroups?.query) return map;
    try {
      const groups = await api.tabGroups.query({});
      for (const g of groups) {
        if (typeof g.id === 'number' && g.title) {
          map.set(g.id, g.title);
        }
      }
    } catch {
      // Tab groups are optional presentation metadata.
    }
    return map;
  }

  async function tryGroupTab(tab) {
    if (!api.tabs?.group || !api.tabGroups) return null;
    try {
      const existing = await api.tabGroups.query({
        windowId: tab.windowId,
        title: MAKA_GROUP_TITLE,
      });
      if (existing.length > 0) {
        await api.tabs.group({ groupId: existing[0].id, tabIds: [tab.id] });
        return MAKA_GROUP_TITLE;
      }
      const groupId = await api.tabs.group({ tabIds: [tab.id] });
      await api.tabGroups.update(groupId, { title: MAKA_GROUP_TITLE, color: 'blue' });
      return MAKA_GROUP_TITLE;
    } catch {
      return null;
    }
  }

  async function handleRequest(method, params = {}) {
    switch (method) {
      case 'ping':
        return { ok: true };

      case 'tabs.list': {
        const [tabs, groups] = await Promise.all([api.tabs.query({}), queryGroupTitles()]);
        return {
          tabs: tabs
            .filter((t) => typeof t.id === 'number')
            .map((t) => serializeTab(t, groups)),
        };
      }

      case 'tabs.create': {
        const createOpts = {
          url: typeof params.url === 'string' && params.url.length > 0 ? params.url : 'about:blank',
          active: params.active ?? true,
        };
        const tab = await api.tabs.create(createOpts);
        const groupTitle = await tryGroupTab(tab);
        const info = serializeTab(tab, new Map());
        if (groupTitle) info.groupTitle = groupTitle;
        return { tab: info };
      }

      case 'tabs.activate': {
        const tabId = params.tabId;
        const tab = await api.tabs.update(tabId, { active: true });
        if (tab?.windowId != null && api.windows?.update) {
          try {
            await api.windows.update(tab.windowId, { focused: true });
          } catch {
            // Best-effort window focus.
          }
        }
        return { ok: true };
      }

      case 'tabs.close': {
        const tabId = params.tabId;
        if (attachedTabs.has(tabId)) {
          attachedTabs.delete(tabId);
          try {
            await api.debugger.detach({ tabId });
          } catch {
            // Tab may already be closing/detached.
          }
        }
        await api.tabs.remove(tabId);
        return { ok: true };
      }

      case 'debugger.attach': {
        const tabId = params.tabId;
        if (attachedTabs.has(tabId)) return { ok: true };
        try {
          await api.debugger.attach({ tabId }, DEBUGGER_VERSION);
        } catch (error) {
          const msg = errMessage(error);
          if (!msg.includes('Another debugger is already attached')) {
            throw error;
          }
        }
        attachedTabs.add(tabId);
        return { ok: true };
      }

      case 'debugger.detach': {
        const tabId = params.tabId;
        attachedTabs.delete(tabId);
        try {
          await api.debugger.detach({ tabId });
        } catch {
          // Idempotent detach.
        }
        return { ok: true };
      }

      case 'debugger.send': {
        const { tabId, method: cdpMethod, params: cdpParams } = params;
        const result = await api.debugger.sendCommand({ tabId }, cdpMethod, cdpParams ?? {});
        return { result: result ?? {} };
      }

      case 'downloads.list': {
        if (!api.downloads?.search) return { downloads: [] };
        const items = await api.downloads.search(params.query ?? {});
        return { downloads: items.map(serializeDownload) };
      }

      default:
        throw new Error('Unsupported extension method: ' + String(method));
    }
  }

  async function onMessage(rawFrame) {
    let message;
    try {
      message = reassembler.accept(rawFrame);
    } catch (error) {
      reassembler.reset();
      sendEvent('protocol.error', { message: errMessage(error) });
      return;
    }
    if (!message || message.type !== 'req') return;
    const { id, method, params } = message;
    try {
      const result = await handleRequest(method, params);
      post({ type: 'res', id, result });
    } catch (error) {
      post({ type: 'res', id, error: errMessage(error) });
    }
  }

  async function detachAll() {
    const ids = Array.from(attachedTabs);
    attachedTabs.clear();
    for (const tabId of ids) {
      try {
        await api.debugger.detach({ tabId });
      } catch {
        // Ignore already-closed tabs.
      }
    }
  }

  function disconnect() {
    const active = port;
    port = null;
    reassembler.reset();
    setBadge(false);
    if (active) {
      try {
        active.disconnect();
      } catch {
        // Ignore.
      }
    }
    void detachAll();
  }

  function connect() {
    if (port) return port;
    const next = api.runtime.connectNative(NATIVE_HOST_NAME);
    port = next;
    reassembler.reset();
    next.onMessage.addListener((frame) => (port === next ? onMessage(frame) : undefined));
    next.onDisconnect.addListener(() => {
      if (port !== next) return;
      port = null;
      reassembler.reset();
      setBadge(false);
      void detachAll();
    });
    setBadge(true);
    const manifest = api.runtime.getManifest?.() ?? {};
    post({
      type: 'hello',
      protocol: 2,
      extensionId: api.runtime.id ?? '',
      version: manifest.version ?? '0.1.0',
    });
    return next;
  }

  function registerListeners() {
    api.debugger?.onEvent?.addListener((source, method, params) => {
      if (typeof source?.tabId !== 'number') return;
      sendEvent('debugger.event', { tabId: source.tabId, method, params: params ?? {} });
    });
    api.debugger?.onDetach?.addListener((source, reason) => {
      if (typeof source?.tabId !== 'number') return;
      attachedTabs.delete(source.tabId);
      sendEvent('debugger.detached', { tabId: source.tabId, reason: reason ?? 'detached' });
    });
    api.tabs?.onRemoved?.addListener((tabId) => {
      attachedTabs.delete(tabId);
      sendEvent('tabs.removed', { tabId });
    });
    api.downloads?.onCreated?.addListener((item) => {
      sendEvent('downloads.changed', { kind: 'created', download: serializeDownload(item) });
    });
    api.downloads?.onChanged?.addListener((delta) => {
      sendEvent('downloads.changed', { kind: 'changed', delta });
    });
    api.action?.onClicked?.addListener(() => {
      if (port) {
        post({ type: 'event', event: 'action.clicked', payload: {} });
      } else {
        connect();
      }
    });
  }

  return { connect, disconnect, registerListeners, handleRequest };
}

if (globalThis.chrome?.runtime?.connectNative) {
  const connector = createConnector(globalThis.chrome);
  connector.registerListeners();
  try {
    connector.connect();
  } catch {
    // User can click the extension icon to reconnect once native host is installed.
  }
}
