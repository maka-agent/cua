// SPDX-License-Identifier: MIT

import { ChunkReassembler, splitOutgoing } from './chunking.mjs';

export const NATIVE_HOST_NAME = 'org.apache.maka.browser_connector';
const DEBUGGER_VERSION = '1.3';
const MAKA_GROUP_TITLE = 'Maka';
const DEFAULT_ACTION_TITLE = 'Connect Maka browser transport';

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
  const autoMutedTabs = new Set();
  const reassembler = new ChunkReassembler();

  function setActionState(state, detail = '') {
    try {
      if (!api?.action) return;
      if (state === 'connected') {
        api.action.setBadgeText({ text: 'ON' });
        api.action.setBadgeBackgroundColor?.({ color: '#16a34a' });
        api.action.setTitle?.({ title: DEFAULT_ACTION_TITLE });
      } else if (state === 'error') {
        api.action.setBadgeText({ text: '!' });
        api.action.setBadgeBackgroundColor?.({ color: '#dc2626' });
        const suffix = detail ? ` (error: ${detail})` : ' (disconnected)';
        api.action.setTitle?.({ title: `${DEFAULT_ACTION_TITLE}${suffix}` });
      } else {
        api.action.setBadgeText({ text: '' });
        api.action.setTitle?.({ title: DEFAULT_ACTION_TITLE });
      }
    } catch {
      // Badge and title are cosmetic only.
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

  function normalizeGroupTitle(raw) {
    if (typeof raw !== 'string') return MAKA_GROUP_TITLE;
    const trimmed = raw.trim();
    if (!trimmed) return MAKA_GROUP_TITLE;
    return trimmed.length > 32 ? trimmed.slice(0, 31) + '…' : trimmed;
  }

  async function tryGroupTab(tab, rawTitle) {
    if (!api.tabs?.group || !api.tabGroups) return null;
    const title = normalizeGroupTitle(rawTitle);
    try {
      const existing = await api.tabGroups.query({
        windowId: tab.windowId,
        title,
      });
      if (existing.length > 0) {
        await api.tabs.group({ groupId: existing[0].id, tabIds: [tab.id] });
        return title;
      }
      const groupId = await api.tabs.group({ tabIds: [tab.id] });
      await api.tabGroups.update(groupId, { title, color: 'blue' });
      return title;
    } catch {
      return null;
    }
  }

  async function muteInactiveTab(tab) {
    if (!tab || tab.active || !api.tabs?.update) return;
    try {
      await api.tabs.update(tab.id, { muted: true });
      autoMutedTabs.add(tab.id);
    } catch {
      // Best-effort mute so background tabs never play surprise audio.
    }
  }

  async function unmuteAutoMutedTab(tabId) {
    if (!autoMutedTabs.delete(tabId) || !api.tabs?.update) return;
    try {
      await api.tabs.update(tabId, { muted: false });
    } catch {
      // Tab may already be closed.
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
          active: params.active ?? false,
        };
        const tab = await api.tabs.create(createOpts);
        await muteInactiveTab(tab);
        const groupTitle = await tryGroupTab(tab, params.groupTitle);
        const info = serializeTab(tab, new Map());
        if (groupTitle) info.groupTitle = groupTitle;
        return { tab: info };
      }

      case 'tabs.activate': {
        const tabId = params.tabId;
        await unmuteAutoMutedTab(tabId);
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
        autoMutedTabs.delete(tabId);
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
        const { tabId, sessionId, method: cdpMethod, params: cdpParams } = params;
        const target =
          typeof sessionId === 'string' && sessionId.length > 0 ? { tabId, sessionId } : { tabId };
        const result = await api.debugger.sendCommand(target, cdpMethod, cdpParams ?? {});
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
    const muted = Array.from(autoMutedTabs);
    for (const tabId of muted) {
      await unmuteAutoMutedTab(tabId);
    }
  }

  function disconnect() {
    const active = port;
    port = null;
    reassembler.reset();
    setActionState('idle');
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
    let next;
    try {
      next = api.runtime.connectNative(NATIVE_HOST_NAME);
    } catch (error) {
      setActionState('error', errMessage(error));
      throw error;
    }
    port = next;
    reassembler.reset();
    next.onMessage.addListener((frame) => (port === next ? onMessage(frame) : undefined));
    next.onDisconnect.addListener(() => {
      if (port !== next) return;
      const reason = api.runtime?.lastError?.message || next.error?.message || '';
      port = null;
      reassembler.reset();
      console.error('[Maka] Native host disconnected:', reason || 'unknown reason');
      setActionState('error', reason);
      void detachAll();
    });
    setActionState('connected');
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
      const payload = { tabId: source.tabId, method, params: params ?? {} };
      if (typeof source.sessionId === 'string' && source.sessionId.length > 0) {
        payload.sessionId = source.sessionId;
      }
      sendEvent('debugger.event', payload);
    });
    api.debugger?.onDetach?.addListener((source, reason) => {
      if (typeof source?.tabId !== 'number') return;
      attachedTabs.delete(source.tabId);
      sendEvent('debugger.detached', { tabId: source.tabId, reason: reason ?? 'detached' });
    });
    api.tabs?.onActivated?.addListener((info) => {
      if (typeof info?.tabId === 'number') {
        void unmuteAutoMutedTab(info.tabId);
      }
    });
    api.tabs?.onRemoved?.addListener((tabId) => {
      attachedTabs.delete(tabId);
      autoMutedTabs.delete(tabId);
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
        try {
          connect();
        } catch (error) {
          console.error('[Maka] Failed to connect native host:', errMessage(error));
        }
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
  } catch (error) {
    console.error('[Maka] Failed to connect native host:', errMessage(error));
  }
}
