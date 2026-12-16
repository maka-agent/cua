// SPDX-License-Identifier: MIT

import test from 'node:test';
import assert from 'node:assert/strict';
import { ChunkReassembler, splitOutgoing } from '../extension_assets/chunking.mjs';
import { createConnector } from '../extension_assets/background.mjs';

test('chunking round-trips large payloads without losing fields', () => {
  const payload = { type: 'res', id: 7, result: { data: 'A'.repeat(250_000) } };
  const frames = splitOutgoing(payload, 32 * 1024);
  assert.ok(frames.length > 5);
  const reassembler = new ChunkReassembler();
  let assembled = null;
  for (const frame of frames) {
    assembled = reassembler.accept(frame);
  }
  assert.deepEqual(assembled, payload);
});

test('tabs.create succeeds even when tabGroups fails and never injects page UI', async () => {
  const sent = [];
  let onMessage;
  let onDisconnect;
  const fakeChrome = {
    runtime: {
      id: 'fnfmlnagfkpoeadlbbojdeidoapkdihk',
      getManifest: () => ({ version: '0.1.0' }),
      connectNative: () => ({
        postMessage: (m) => sent.push(m),
        disconnect: () => {},
        onMessage: { addListener: (fn) => { onMessage = fn; } },
        onDisconnect: { addListener: (fn) => { onDisconnect = fn; } },
      }),
    },
    action: {
      setBadgeText: () => {},
      setBadgeBackgroundColor: () => {},
      onClicked: { addListener: () => {} },
    },
    tabs: {
      query: async () => [{ id: 10, windowId: 1, url: 'https://example.com', title: 'Example', active: true, pinned: false, groupId: 3 }],
      create: async (opts) => ({ id: 42, windowId: 1, url: opts.url, title: '', active: true, pinned: false }),
      update: async () => ({ id: 42, windowId: 1 }),
      remove: async () => {},
      group: async () => { throw new Error('tab groups unavailable'); },
      onRemoved: { addListener: () => {} },
    },
    tabGroups: {
      query: async () => [{ id: 3, title: 'Maka' }],
      update: async () => {},
    },
    debugger: {
      attach: async () => {},
      detach: async () => {},
      sendCommand: async (_target, method, params) => ({ echo: method, params }),
      onEvent: { addListener: () => {} },
      onDetach: { addListener: () => {} },
    },
    downloads: {
      search: async () => [],
      onCreated: { addListener: () => {} },
      onChanged: { addListener: () => {} },
    },
  };

  const conn = createConnector(fakeChrome);
  conn.registerListeners();
  conn.connect();
  assert.equal(sent[0].type, 'hello');
  assert.equal(sent[0].protocol, 2);

  await onMessage({ type: 'req', id: 1, method: 'tabs.list', params: {} });
  assert.deepEqual(sent[1], {
    type: 'res',
    id: 1,
    result: {
      tabs: [{ id: 10, windowId: 1, url: 'https://example.com', title: 'Example', active: true, pinned: false, groupTitle: 'Maka' }],
    },
  });

  await onMessage({ type: 'req', id: 2, method: 'tabs.create', params: { url: 'about:blank' } });
  assert.equal(sent[2].type, 'res');
  assert.equal(sent[2].id, 2);
  assert.equal(sent[2].error, undefined);
  assert.equal(sent[2].result.tab.id, 42);

  await onMessage({ type: 'req', id: 3, method: 'debugger.attach', params: { tabId: 42 } });
  assert.deepEqual(sent[3], { type: 'res', id: 3, result: { ok: true } });

  await onMessage({ type: 'req', id: 4, method: 'debugger.send', params: { tabId: 42, method: 'Page.navigate', params: { url: 'https://news.ycombinator.com' } } });
  assert.deepEqual(sent[4], {
    type: 'res',
    id: 4,
    result: { result: { echo: 'Page.navigate', params: { url: 'https://news.ycombinator.com' } } },
  });

  onDisconnect();
});

test('tabs.create defaults to background, mutes until user activates, and applies custom groupTitle', async () => {
  const updates = [];
  const groupUpdates = [];
  let onActivatedCb = null;
  const api = {
    tabs: {
      create: async (opts) => ({
        id: 42,
        windowId: 7,
        url: opts.url,
        active: Boolean(opts.active),
        pinned: false,
        groupId: -1,
      }),
      update: async (id, patch) => {
        updates.push({ id, patch });
        return { id, windowId: 7, ...patch };
      },
      group: async () => 99,
      onActivated: { addListener: (cb) => { onActivatedCb = cb; } },
      onRemoved: { addListener: () => {} },
    },
    tabGroups: {
      query: async () => [],
      update: async (groupId, patch) => { groupUpdates.push({ groupId, patch }); },
    },
  };
  const connector = createConnector(api);
  connector.registerListeners();

  const res = await connector.handleRequest('tabs.create', {
    url: 'https://example.com',
    groupTitle: '  Release Verification  ',
  });
  assert.equal(res.tab.active, false);
  assert.equal(res.tab.groupTitle, 'Release Verification');
  assert.deepEqual(updates, [{ id: 42, patch: { muted: true } }]);
  assert.deepEqual(groupUpdates, [{ groupId: 99, patch: { title: 'Release Verification', color: 'blue' } }]);

  // When user clicks the tab, auto-mute is automatically lifted.
  onActivatedCb({ tabId: 42 });
  await new Promise((r) => setTimeout(r, 10));
  assert.deepEqual(updates[1], { id: 42, patch: { muted: false } });
});

test('debugger.send and debugger.onEvent preserve child sessionId for OOPIF frames', async () => {
  const sentToHost = [];
  const sendCommandCalls = [];
  let messageListener = null;
  let debuggerEventListener = null;

  const port = {
    onMessage: { addListener: (fn) => { messageListener = fn; } },
    onDisconnect: { addListener: () => {} },
    postMessage: (msg) => sentToHost.push(msg),
    disconnect: () => {},
  };

  const api = {
    runtime: {
      id: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
      getManifest: () => ({ version: '0.1.0' }),
      connectNative: () => port,
    },
    action: {
      onClicked: { addListener: () => {} },
      setBadgeText: () => {},
      setBadgeBackgroundColor: () => {},
    },
    debugger: {
      attach: async () => {},
      detach: async () => {},
      sendCommand: async (target, method, params) => {
        sendCommandCalls.push({ target, method, params });
        return { ok: true };
      },
      onEvent: { addListener: (fn) => { debuggerEventListener = fn; } },
      onDetach: { addListener: () => {} },
    },
    tabs: {
      query: async () => [],
      onRemoved: { addListener: () => {} },
      onActivated: { addListener: () => {} },
    },
    downloads: { onChanged: { addListener: () => {} } },
  };

  const connector = createConnector(api);
  connector.registerListeners();
  connector.connect();

  await messageListener({
    type: 'req',
    id: 42,
    method: 'debugger.send',
    params: {
      tabId: 7,
      sessionId: 'child-session-1',
      method: 'Page.getFrameTree',
      params: {},
    },
  });

  assert.equal(sendCommandCalls.length, 1);
  assert.deepEqual(sendCommandCalls[0].target, { tabId: 7, sessionId: 'child-session-1' });
  assert.equal(sendCommandCalls[0].method, 'Page.getFrameTree');

  debuggerEventListener(
    { tabId: 7, sessionId: 'child-session-1' },
    'DOM.documentUpdated',
    { rev: 1 },
  );
  const forwarded = sentToHost.find(
    (m) => m.type === 'event' && m.event === 'debugger.event',
  );
  assert.ok(forwarded);
  assert.equal(forwarded.payload.tabId, 7);
  assert.equal(forwarded.payload.sessionId, 'child-session-1');
  assert.equal(forwarded.payload.method, 'DOM.documentUpdated');
});
