// Composition of maka Chrome transport leaves. Host retains its existing logical ledger and engine.
import { ConnectorError } from './connector.mjs';
import { readUserTab } from './user-tab-context.mjs';
import { userHistory } from './user-history.mjs';
import { ClaimPreparation } from './claim-preparation.mjs';
import { validateExpandedHeaders } from './scoped-headers.mjs';
import { ExtensionDownloads } from './extension-downloads.mjs';
import { PreparedBrowserConnector } from './prepared-connector.mjs';
import {
  CreatedTabPresentation,
  CreatedTabPresentationError,
} from './created-tab-presentation.mjs';
import { TabPreparation } from './tab-preparation.mjs';
import { FixedUi, RetainedTabPresentation } from './fixed-ui.mjs';
import {
  captureFixedSession,
  captureSessionContext,
  captureSessionScope,
  exactFields,
  captureLogicalTabProjection,
  LOGICAL_TABS_KEY,
  sameSessionContext,
} from './session-preparation.mjs';
export class ExtensionBrowserConnector extends PreparedBrowserConnector {
  constructor(chrome, options = {}) {
    super(chrome, options);
    this.tabPreparation = new TabPreparation(chrome, {
      family: options.browserFamily ?? 'chrome',
      assertAdmission: (context, id) => this.admittedTab(context.owner, id, context.generation),
      ...(options.now ? { now: options.now } : {}),
      ...(options.sleep ? { sleep: options.sleep } : {}),
    });
    this.prepareUserTab = (owner, params, context) =>
      this.tabPreparation.prepare({ owner, generation: context.generation }, params.tabId);
    this.presentation = new CreatedTabPresentation(chrome, {
      resolveCreated: (scope) => this.currentCreationScope(scope),
      randomUUID: this.randomUUID,
    });
    this.downloadObserver = new ExtensionDownloads(chrome, {
      hasActiveControl: () =>
        this.accepting &&
        ([...this.records.values()].some(
          (record) => record.state === 'owned' && record.attachedAck && this.live(record),
        ) ||
          [...this.creations.values()].some(
            (receipt) =>
              !receipt.closed &&
              !receipt.closeStarted &&
              receipt.generation === this.generation &&
              !this.closedOwners.has(receipt.owner),
          ) || [...this.records.values()].some((record) =>
            this.fixedSessionCurrent(record, record.logicalPreparation))),
      emit: (download) => {
        if (!this.accepting || !this.generation) return;
        this.emit({ kind: 'download_changed', protocol: 1, generation: this.generation, download });
      },
    });
    this.claimPreparation = new ClaimPreparation(chrome, {
      resolveClaim: (record) => this.logicalPreparationCurrent(record),
      emit: (message) => this.emit(message),
      onCleanup: (record) => {
        if (record.logicalPreparation?.kind !== 'session') this.emit({
          kind: 'effects_cleanup',
          protocol: 1,
          generation: record.generation,
          owner: record.owner,
          claim: record.token,
          effect: 'fixed_preparation',
          cleanupConfirmed: this.claimPreparation.cleanupConfirmed(record),
          ...(record.logicalPreparation
            ? { wireContext: record.logicalPreparation.wireContext }
            : {}),
        });
        this.retire(record);
      },
    });
    this.activationSequence = 0;
    this.logicalInitialized = false;
    this.logicalStorageFailure = null;
    this.logicalWrites = Promise.resolve();
    this.nextLogicalSequence = 0;
    this.nextLogicalRequest = 0;
    this.retentionPresentation = new RetainedTabPresentation(chrome, {
      records: () => this.records, chromeSessionId: () => this.chromeSessionId,
    });
    this.fixedUi = new FixedUi(chrome, {
      retention: this.retentionPresentation,
      resolveCurrent: (record, scope, mode) => this.fixedSessionCurrent(record, scope, mode),
      isGone: (record) => record.tabRemoved === true,
      currentScopes: () => [...this.records.values()].flatMap((record) => {
        const scope = record.logicalPreparation;
        return scope?.uiStarted && this.fixedSessionCurrent(record, scope) ? [[record, scope]] : [];
      }),
    });
    chrome.tabs.onActivated.addListener((info) => this.onActivated(info));
    chrome.webNavigation?.onCommitted?.addListener((event) => {
      if (event.frameId === 0) this.refreshFixedSessionUi(event.tabId);
    });
  }
  async initialize() {
    if (this.logicalStorageFailure)
      throw new ConnectorError('storage_unavailable', 'logical tab storage has an unresolved write');
    const initialized = await super.initialize();
    if (!this.logicalInitialized) {
      const storage = this.chrome.storage?.session;
      if (!storage || typeof storage.get !== 'function' || typeof storage.set !== 'function')
        throw new ConnectorError('storage_unsupported', 'logical tab persistence needs chrome.storage.session');
      const stored = (await storage.get(LOGICAL_TABS_KEY))[LOGICAL_TABS_KEY];
      if (stored === undefined) {
        this.chromeSessionId = this.randomUUID();
      } else {
        if (!exactFields(stored, ['schema', 'chromeSessionId', 'tabs']) || stored.schema !== 1
          || typeof stored.chromeSessionId !== 'string' || !stored.chromeSessionId.trim()
          || stored.chromeSessionId.length > 128
          || !Array.isArray(stored.tabs) || stored.tabs.length > 1000)
          throw new ConnectorError('storage_invalid', 'logical tab projection storage is not recognized');
        this.chromeSessionId = stored.chromeSessionId;
        const ids = new Set(), leases = new Set(), sequences = new Set();
        for (const value of stored.tabs) {
          const logical = captureLogicalTabProjection(value, this.chromeSessionId);
          if (ids.has(logical.tabId) || leases.has(logical.logicalLeaseId) || sequences.has(logical.sequence))
            throw new ConnectorError('storage_invalid', 'logical tab projection has duplicate identities');
          ids.add(logical.tabId); leases.add(logical.logicalLeaseId); sequences.add(logical.sequence);
          this.nextLogicalSequence = Math.max(this.nextLogicalSequence, logical.sequence);
          // Metadata only. No old owner, generation, resource token, claim, grant,
          // attached flag, preparation policy or physical proof is restored.
          this.records.set(logical.tabId, { tabId: logical.tabId, owner: null, generation: null,
            physical: null, physicalGone: false, tabRemoved: false, logicalLease: logical });
        }
      }
      if (!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(this.chromeSessionId))
        throw new ConnectorError('storage_invalid', 'Chrome session identity must be a canonical UUID');
      this.instanceId = this.chromeSessionId;
      await this.persistLogicalTabs();
      this.logicalInitialized = true;
    }
    if (!this.retentionPresentation.initialized) {
      try { await this.retentionPresentation.initialize(); }
      catch (error) { this.retentionPresentation.storageFailure = String(error?.message ?? error); }
    }
    // Cosmetic storage failure disables that presentation capability only.
    // It cannot prevent the existing browser/physical cleanup service starting.
    return initialized;
  }
  async persistLogicalTabs() {
    const write = this.logicalWrites.then(async () => {
      const tabs = [...this.records.values()].flatMap((record) =>
        record.logicalLease && !record.tabRemoved
          ? [captureLogicalTabProjection(record.logicalLease, this.chromeSessionId)] : []);
      if (tabs.length > 1000)
        throw new ConnectorError('storage_budget', 'logical tab projection budget is exhausted');
      await this.chrome.storage.session.set({ [LOGICAL_TABS_KEY]: {
        schema: 1, chromeSessionId: this.chromeSessionId, tabs,
      } });
      return tabs;
    });
    this.logicalWrites = write.catch(() => {});
    try { return await write; }
    catch (error) {
      this.logicalStorageFailure = String(error?.message ?? error);
      throw new ConnectorError('outcome_unknown', 'logical tab projection write was not acknowledged',
        { storageError: this.logicalStorageFailure });
    }
  }
  logicalContext(value) {
    if (!this.logicalInitialized || this.logicalStorageFailure)
      throw new ConnectorError('storage_unavailable', 'logical tab storage is not ready or has an unknown write');
    return captureSessionContext(value);
  }
  orphanLogicalRecord(record) {
    if (this.records.get(record.tabId) !== record || !record.logicalLease
      || record.physical || !this.closedOwners.has(record.owner)
      || !this.attachmentCleanupConfirmed(record)) return;
    const previousOwner = record.owner;
    record.owner = null; record.generation = null;
    delete record.logicalPreparation; delete record.preparation; delete record.headerScope;
    delete record.headerCleanupPromise;
    for (const [token, creation] of this.creations)
      if (creation.owner === previousOwner && creation.tabId === record.tabId && creation.settled)
        this.creations.delete(token);
  }
  reserveResource(owner, id) {
    const previous = this.records.get(id);
    if (previous?.presentationMetadata === true && previous.owner === null
      && previous.generation === null && !previous.logicalLease && !previous.physical
      && !previous.logicalPreparation && !previous.preparation && !previous.headerScope) {
      // A cosmetic metadata shell owns nothing. Reuse the original reservation
      // checks rather than allowing presentation state to block a real claim.
      this.records.delete(id);
      try {
        const record = super.reserveResource(owner, id);
        for (const name of ['finalizedBadge', 'faviconSource', 'presentationTracked', 'presentationMetadata', 'pendingRestore'])
          if (Object.hasOwn(previous, name)) record[name] = previous[name];
        record.presentationRevision = (previous.presentationRevision ?? 0) + 1;
        return record;
      } catch (error) { if (!this.records.has(id)) this.records.set(id, previous); throw error; }
    }
    return super.reserveResource(owner, id);
  }
  reserveLogicalProjection(owner, id, context) {
    const record = this.records.get(id), logical = record?.logicalLease;
    if (!logical) return;
    if (logical.hostSessionId !== context.hostSessionId && logical.phase !== 'handoff')
      throw new ConnectorError('tab_busy', 'another logical Host session still owns this tab');
    if (record.owner === owner && record.generation === this.generation) return;
    if (record.owner !== null || record.generation !== null || record.physical
      || record.logicalPreparation || record.preparation || record.headerScope)
      throw new ConnectorError('tab_busy', 'previous physical or preparation cleanup is not confirmed');
    // A current Host reservation may request a fresh effect. Only its actual
    // successful claim ACK below can replace a handed-off projection's SID.
    this.records.delete(id);
    const reserved = this.reserveResource(owner, id);
    reserved.logicalLease = logical;
  }
  activateLogicalContext(context, requestOrder) {
    let changed = false;
    for (const record of this.records.values()) {
      const previous = record.logicalLease;
      if (previous?.hostSessionId !== context.hostSessionId
        || (record.logicalActivationOrder ?? 0) > requestOrder) continue;
      record.logicalActivationOrder = requestOrder;
      if (previous.hostTurnId === context.hostTurnId) continue;
      record.logicalLease = captureLogicalTabProjection({ ...previous,
        hostTurnId: context.hostTurnId, status: null, phase: 'live' }, this.chromeSessionId);
      changed = true;
    }
    return changed;
  }
  rememberLogicalTab(owner, id, context, origin, requestOrder) {
    const record = this.reserveResource(owner, id);
    const previous = record.logicalLease;
    if ((record.logicalActivationOrder ?? 0) > requestOrder)
      throw new ConnectorError('outcome_unknown', 'an older claim result cannot replace current logical context');
    const transferred = previous && previous.hostSessionId !== context.hostSessionId;
    if (transferred && previous.phase !== 'handoff')
      throw new ConnectorError('tab_busy', 'an active foreign logical lease cannot be replaced');
    const sameTurn = previous?.hostSessionId === context.hostSessionId
      && previous?.hostTurnId === context.hostTurnId;
    const sequence = (!transferred && previous?.sequence) || ++this.nextLogicalSequence;
    if (!Number.isSafeInteger(sequence) || sequence <= 0)
      throw new ConnectorError('storage_budget', 'logical tab insertion sequence is exhausted');
    record.logicalLease = captureLogicalTabProjection({
      chromeSessionId: this.chromeSessionId,
      logicalLeaseId: !transferred && previous?.logicalLeaseId || this.randomUUID(),
      tabId: id, hostSessionId: context.hostSessionId, hostTurnId: context.hostTurnId,
      origin: transferred ? 'user_claimed' : previous?.origin ?? origin,
      status: sameTurn ? previous.status : null,
      phase: 'live', sequence,
    }, this.chromeSessionId);
    record.logicalActivationOrder = requestOrder;
    if (transferred)
      for (const [token, creation] of this.creations)
        if (creation.tabId === id) this.creations.delete(token);
    for (const creation of this.creations.values())
      if (creation.owner === owner && creation.tabId === id && creation.creationAck) {
        creation.logicalLeaseId = record.logicalLease.logicalLeaseId;
        creation.logicalHostSessionId = record.logicalLease.hostSessionId;
      }
    void this.retentionPresentation.active(record).catch(() => {});
    return record.logicalLease;
  }
  async finishLogicalTurn(owner, params, wireContext) {
    if (!exactFields(params, ['keep']) || params.keep !== null)
      throw new ConnectorError('invalid_request', 'Host-owned logical finish accepts only keep:null');
    const context = this.logicalContext(wireContext);
    const selected = [...this.records.values()].filter((record) =>
      record.logicalLease?.hostSessionId === context.hostSessionId
      && record.logicalLease?.hostTurnId === context.hostTurnId);
    for (const record of selected)
      if (record.physical || record.logicalPreparation || !this.attachmentCleanupConfirmed(record))
        throw new ConnectorError('outcome_unknown', 'logical finish requires prior actual physical and effect cleanup');
    const kept = [], released = [];
    for (const record of selected) {
      const logical = record.logicalLease;
      if (logical.status === 'handoff') {
        record.logicalLease = captureLogicalTabProjection({ ...logical, status: null, phase: 'handoff' }, this.chromeSessionId);
        record.owner = null; record.generation = null;
        delete record.logicalPreparation; delete record.preparation; delete record.headerScope;
        delete record.headerCleanupPromise;
        kept.push(record.logicalLease);
      } else {
        released.push({ logicalLeaseId: logical.logicalLeaseId, tabId: logical.tabId,
          origin: logical.origin, status: logical.status });
        delete record.logicalLease;
        if (record.finalizedBadge || record.presentationTracked) {
          record.owner = null; record.generation = null; record.presentationMetadata = true;
          delete record.logicalPreparation; delete record.preparation; delete record.headerScope;
          delete record.headerCleanupPromise;
          if (!record.finalizedBadge) record.pendingRestore = true;
        }
        else this.records.delete(record.tabId);
      }
      for (const [token, creation] of this.creations)
        if (logical.status !== 'handoff' && creation.owner === owner
          && creation.tabId === record.tabId && creation.settled)
          this.creations.delete(token);
    }
    const committed = await this.persistLogicalTabs();
    if (kept.some((logical) => !committed.some((value) =>
      value.logicalLeaseId === logical.logicalLeaseId && value.phase === 'handoff')))
      throw new ConnectorError('outcome_unknown', 'a kept logical tab changed before durable finish acknowledgement');
    try { await this.retentionPresentation.persist(); }
    catch (error) { this.retentionPresentation.storageFailure = String(error?.message ?? error); }
    for (const logical of [...kept, ...released]) this.retentionPresentation.schedule(logical.tabId);
    return { turnFinished: true, hostSessionId: context.hostSessionId, hostTurnId: context.hostTurnId,
      logicalLeaseCommit: { chromeSessionId: this.chromeSessionId, kept, released } };
  }
  logicalActivationPreflight(owner, method, params, context) {
    const only = (required, optional = []) => params && typeof params === 'object'
      && !Array.isArray(params) && required.every((key) => Object.hasOwn(params, key))
      && Object.keys(params).every((key) => required.includes(key) || optional.includes(key));
    const validTab = (id) => Number.isSafeInteger(id) && id > 0;
    const invalid = () => { throw new ConnectorError('invalid_request', 'logical activation fields are not recognized'); };
    if (method === 'inventory' && params.sessionOnly === true) {
      if (!only(['sessionOnly', 'knownTabIds']) || !Array.isArray(params.knownTabIds)
        || params.knownTabIds.some((id) => !validTab(id))
        || new Set(params.knownTabIds).size !== params.knownTabIds.length) invalid();
      return true;
    }
    if (method === 'resolve' && params.sessionOnly === true) {
      if (!only(['rawId', 'sessionOnly'], ['committedUrlOnly']) || typeof params.rawId !== 'string'
        || !params.rawId || !validTab(Number(params.rawId))
        || (Object.hasOwn(params, 'committedUrlOnly') && typeof params.committedUrlOnly !== 'boolean')) invalid();
      return true;
    }
    if (method === 'prepareSessionTab') {
      const captured = captureFixedSession(params, context);
      if (!this.fixedSessionAvailable())
        throw new ConnectorError('unsupported', 'fixed session service is not ready');
      this.reserveLogicalProjection(owner, captured.tabId, context);
      this.admittedTab(owner, captured.tabId, this.generation);
      return true;
    }
    if (method === 'attach' || (method === 'prepareUserTab' && params.sessionOnly === true)) {
      if (!only(['tabId'], method === 'prepareUserTab' ? ['sessionOnly'] : []) || !validTab(params.tabId)) invalid();
      this.reserveLogicalProjection(owner, params.tabId, context);
      this.admittedTab(owner, params.tabId, this.generation);
      return true;
    }
    if (method === 'createTab') {
      if (!only([], ['windowId']) || (Object.hasOwn(params, 'windowId')
        && (!Number.isSafeInteger(params.windowId) || params.windowId < 0))) invalid();
      return true;
    }
    if (method === 'createSessionPopupTab') {
      const captured = captureSessionScope(params, context);
      const { scope } = this.fixedSessionScope(owner, captured);
      if (!sameSessionContext(scope.wireContext, context))
        throw new ConnectorError('claim_revoked', 'popup logical scope is not current');
      return true;
    }
    if (['prepareClaim', 'markTab', 'createPopupTab'].includes(method)) {
      const fields = method === 'prepareClaim' ? ['claim', 'document', 'policy']
        : method === 'markTab' ? ['claim', 'status'] : ['claim'];
      if (!only(fields)) invalid();
      const record = this.owned(owner, params.claim);
      if (record.state !== 'owned' || !record.attachedAck || !this.live(record))
        throw new ConnectorError('claim_revoked', 'logical activation requires its current physical claim');
      if (method === 'prepareClaim') {
        if (!exactFields(params.document, ['frameId', 'loaderId', 'url'])
          || !exactFields(params.policy, ['popupEnabled', 'headerEnabled', 'headers'])) invalid();
        this.captureLogicalPreparation(record, { wireContext: context,
          document: params.document, ...params.policy });
      } else {
        const scope = record.logicalPreparation;
        if (!scope || !this.logicalPreparationCurrent(record)
          || !sameSessionContext(scope.wireContext, context)
          || (scope.kind === 'session' && (scope.phase !== 'ready' || !this.fixedSessionCurrent(record, scope))))
          throw new ConnectorError('claim_revoked', 'logical activation scope is no longer current');
        if (method === 'markTab' && !['handoff', 'deliverable'].includes(params.status)) invalid();
        if (method === 'createPopupTab' && scope.kind === 'session')
          throw new ConnectorError('preparation_pending', 'fixed session popup requires its exact logical receipt');
      }
      return true;
    }
    return false;
  }
  logicalPostEffectError(method, result, error) {
    if (['attach', 'createTab', 'createPopupTab', 'createSessionPopupTab', 'prepareSessionTab'].includes(method)
      || (method === 'prepareUserTab' && result?.sessionOnly === true))
      return new ConnectorError('outcome_unknown', 'physical resource ACK exists but logical settlement is unconfirmed',
        { acknowledgedResult: result, logicalError: String(error?.message ?? error) });
    return error;
  }
  async dispatch(owner, method, params, wireContext) {
    const cleanup = ['detach', 'closeTab', 'stopCreatedTab', 'clearScopedHeaders',
      'clearSessionPreparation', 'closeOwner'].includes(method);
    const context = wireContext === undefined ? null
      : cleanup ? captureSessionContext(wireContext) : this.logicalContext(wireContext);
    if (method === 'finishTurn') return this.finishLogicalTurn(owner, params, wireContext);
    const requestOrder = context ? ++this.nextLogicalRequest : 0;
    if (!Number.isSafeInteger(requestOrder))
      throw new ConnectorError('request_budget', 'logical request ordering is exhausted');
    if (context && this.logicalActivationPreflight(owner, method, params, context)) {
      // Activation is logical metadata, not a page grant. Commit it after the
      // normal closed-input/owner preflight and before any business Chrome call.
      if (this.activateLogicalContext(context, requestOrder)) await this.persistLogicalTabs();
    }
    if (context && method === 'inventory' && params.sessionOnly === true && Array.isArray(params.knownTabIds)) {
      if (params.knownTabIds.some((id) => !Number.isSafeInteger(id) || id <= 0)
        || new Set(params.knownTabIds).size !== params.knownTabIds.length)
        throw new ConnectorError('invalid_request', 'session inventory candidates must be unique positive safe IDs');
      const knownTabIds = [...new Set([...params.knownTabIds, ...[...this.records.values()]
        .filter((record) => record.logicalLease?.hostSessionId === context.hostSessionId)
        .sort((left, right) => left.logicalLease.sequence - right.logicalLease.sequence)
        .map((record) => record.tabId)])];
      params = { ...params, knownTabIds };
    }
    const result = await this.dispatchPrepared(owner, method, params, wireContext);
    let logical, acknowledgedClaim, acknowledgedFixedScope, acknowledgedPreparedTabId;
    try {
      if (context && method === 'attach' && typeof result?.claim === 'string') {
        const record = this.owned(owner, result.claim);
        if (record.tabId !== params.tabId || record.state !== 'owned'
          || !record.attachedAck || !this.live(record))
          throw new ConnectorError('outcome_unknown', 'fresh claim ended before logical acknowledgement');
        acknowledgedClaim = result.claim;
        const created = [...this.creations.values()].some((receipt) => receipt.owner === owner
          && receipt.tabId === params.tabId && receipt.creationAck && !receipt.closed);
        logical = this.rememberLogicalTab(owner, params.tabId, context,
          created ? 'agent_created' : 'user_claimed', requestOrder);
      } else if (context && ['createTab', 'createPopupTab', 'createSessionPopupTab'].includes(method)
        && typeof result?.creation === 'string' && Number.isSafeInteger(result.tab?.id)) {
        logical = this.rememberLogicalTab(owner, result.tab.id, context, 'agent_created', requestOrder);
      } else if (context && method === 'prepareSessionTab' && result?.sessionOnly === true
        && Number.isSafeInteger(result.tab?.id)) {
        const record = this.records.get(result.tab.id);
        const scope = record?.logicalPreparation;
        if (!record || record.owner !== owner || record.generation !== this.generation
          || scope?.kind !== 'session' || scope.scopeId !== result.preparation?.scopeId
          || scope.phase !== 'ready' || !this.fixedSessionCurrent(record, scope))
          throw new ConnectorError('outcome_unknown', 'fixed session preparation ended before logical acknowledgement');
        acknowledgedFixedScope = { tabId: result.tab.id, scopeId: scope.scopeId };
        const created = [...this.creations.values()].some((receipt) => receipt.owner === owner
          && receipt.tabId === result.tab.id && receipt.creationAck && !receipt.closed);
        logical = this.rememberLogicalTab(owner, result.tab.id, context,
          created ? 'agent_created' : 'user_claimed', requestOrder);
      } else if (context && method === 'prepareUserTab' && params?.sessionOnly === true
        && Number.isSafeInteger(result.tab?.id)) {
        acknowledgedPreparedTabId = result.tab.id;
        const created = [...this.creations.values()].some((receipt) => receipt.owner === owner
          && receipt.tabId === result.tab.id && receipt.creationAck && !receipt.closed);
        logical = this.rememberLogicalTab(owner, result.tab.id, context,
          created ? 'agent_created' : 'user_claimed', requestOrder);
      } else if (context && method === 'markTab' && result?.marked === true) {
        const record = this.owned(owner, params.claim);
        if (!record.logicalLease || record.logicalLease.hostSessionId !== context.hostSessionId
          || record.logicalLease.hostTurnId !== context.hostTurnId)
          throw new ConnectorError('claim_revoked', 'mark has no actual current logical lease projection');
        record.logicalLease = captureLogicalTabProjection({ ...record.logicalLease, status: result.status }, this.chromeSessionId);
        logical = record.logicalLease;
      }
    } catch (error) { throw this.logicalPostEffectError(method, result, error); }
    if (logical) {
      let committed;
      try { committed = await this.persistLogicalTabs(); }
      catch (error) { throw this.logicalPostEffectError(method, result, error); }
      if (!committed.some((value) => value.logicalLeaseId === logical.logicalLeaseId
        && value.hostSessionId === logical.hostSessionId && value.hostTurnId === logical.hostTurnId
        && value.status === logical.status))
        throw this.logicalPostEffectError(method, result,
          new ConnectorError('outcome_unknown', 'logical resource changed before its durable acknowledgement'));
    }
    if (acknowledgedClaim) {
      const record = this.claims.get(acknowledgedClaim);
      if (!record || record.owner !== owner || record.state !== 'owned'
        || !record.attachedAck || !this.live(record))
        throw this.logicalPostEffectError(method, result,
          new ConnectorError('outcome_unknown', 'fresh claim ended during durable logical acknowledgement'));
    }
    if (acknowledgedFixedScope) {
      const record = this.records.get(acknowledgedFixedScope.tabId);
      const scope = record?.logicalPreparation;
      if (!record || record.owner !== owner || record.generation !== this.generation
        || scope?.kind !== 'session' || scope.scopeId !== acknowledgedFixedScope.scopeId
        || scope.phase !== 'ready' || !this.fixedSessionCurrent(record, scope)
        || record.logicalLease?.logicalLeaseId !== logical.logicalLeaseId)
        throw this.logicalPostEffectError(method, result,
          new ConnectorError('outcome_unknown', 'fixed session preparation ended during durable logical acknowledgement'));
    }
    if (acknowledgedPreparedTabId !== undefined) {
      const record = this.records.get(acknowledgedPreparedTabId);
      if (!record || record.tabRemoved || record.owner !== owner || record.generation !== this.generation
        || record.logicalLease?.logicalLeaseId !== logical.logicalLeaseId)
        throw this.logicalPostEffectError(method, result,
          new ConnectorError('outcome_unknown', 'prepared tab ended during durable logical acknowledgement'));
    }
    if (logical) {
      if (method !== 'prepareSessionTab') result.logicalLease = logical;
      if (result.tab) result.tab.logicalLease = logical;
    }
    if (context && result?.tab) {
      const projection = this.records.get(result.tab.id)?.logicalLease;
      if (projection?.hostSessionId === context.hostSessionId) result.tab.logicalLease = projection;
    }
    if (context && Array.isArray(result?.tabs))
      for (const tab of result.tabs) {
        const projection = this.records.get(tab.id)?.logicalLease;
        if (projection?.hostSessionId === context.hostSessionId) tab.logicalLease = projection;
      }
    return result;
  }
  hello() {
    const result = super.hello();
    result.capabilities.logicalLeasePersistence = this.logicalInitialized && !this.logicalStorageFailure;
    result.capabilities.retainedTabPresentation = this.retentionPresentation.initialized
      && !this.retentionPresentation.storageFailure && this.fixedUi.available();
    result.capabilities.userTabsOrder = 'host';
    result.capabilities.headerScope = 'claim';
    result.capabilities.createdPresentationOwner = 'host';
    result.capabilities.cursorPresentationOwner = 'host';
    result.capabilities.cursorHideOwner = 'host';
    result.capabilities.turnLifecycleOwner = 'host';
    // attach() only observes target identity around debugger attachment.
    result.capabilities.attachmentPreparation = 'metadata_only';
    result.capabilities.explicitClaimPreparation = true;
    result.capabilities.sessionPreparation = this.fixedSessionAvailable()
      ? 'explicit_fixed' : 'metadata_only';
    result.capabilities.sessionTabResolution = true;
    result.capabilities.sessionTabInventory = true;
    result.capabilities.sessionCommittedUrl = true;
    result.capabilities.userTabContextRead = !!this.chrome.scripting?.executeScript;
    result.capabilities.downloadNotifications = true;
    result.capabilities.userHistory = typeof this.chrome.history?.search === 'function';
    result.capabilities.tabPreparation = true;
    result.capabilities.createdPresentation = true;
    return result;
  }
  async readUserTabContext(owner, params, wireContext) {
    if (typeof wireContext?.hostSessionId !== 'string' || !wireContext.hostSessionId
        || typeof wireContext?.hostTurnId !== 'string' || !wireContext.hostTurnId)
      throw new ConnectorError('context_required', 'user-tab reads require captured Host session and turn');
    const generation = this.generation;
    try {
      const value = await readUserTab(this.chrome, params,
        () => this.admittedTab(owner, params.tabId, generation));
      return { value };
    } catch (error) {
      if (error?.message === 'The selected tab changed while being read')
        throw new ConnectorError('tab_changed', error.message);
      throw error;
    }
  }

  fixedSessionAvailable() {
    return this.headersInitialized && !this.headers.uncertain && !this.observer.failed
      && this.claimPreparation.available() && this.fixedUi.available();
  }
  fixedSessionCurrent(record, scope, mode = 'live') {
    const exact = scope?.kind === 'session' && this.records.get(record.tabId) === record
      && record.logicalPreparation === scope && scope.generation === record.generation
      && scope.owner === record.owner;
    return exact && (mode === 'cleanup' || (!scope.ending
      && ['preparing', 'ready'].includes(scope.phase) && this.sessionPreparationCurrent(record)));
  }
  async prepareFixedSession(owner, params, wireContext) {
    const captured = captureFixedSession(params, wireContext);
    if (!this.fixedSessionAvailable())
      throw new ConnectorError('unsupported', 'fixed session preparation has no available fixed UI service');
    // A known competing creation must not allocate a resource owned by its caller.
    this.admittedTab(owner, captured.tabId, this.generation);
    const record = this.reserveResource(owner, captured.tabId);
    const current = record.logicalPreparation;
    const fingerprint = JSON.stringify([captured.wireContext, captured.policy, captured.ui]);
    if (current) {
      if (current.kind === 'session' && current.scopeId === captured.scopeId
        && current.fingerprint === fingerprint && !current.ending) {
        if (current.phase === 'ready') return current.result;
        if (current.phase === 'preparing') return current.pending;
        throw new ConnectorError('outcome_unknown', 'the exact fixed preparation remains unsettled; it was not replayed',
          { tabId: record.tabId, scopeId: current.scopeId });
      }
      throw new ConnectorError('preparation_pending', 'clear the exact existing preparation before replacing its scope');
    }
    if (record.headerScope && !this.headers.statusForClaim(record.headerScope).cleanupConfirmed)
      throw new ConnectorError('preparation_pending', 'existing scoped headers require confirmed cleanup');
    const scope = {
      kind: 'session', scopeId: captured.scopeId, key: captured.scopeId,
      generation: record.generation, owner: record.owner,
      wireContext: captured.wireContext, policy: captured.policy, uiCapture: captured.ui,
      fingerprint, ending: false, phase: 'preparing', cleanupConfirmed: false,
    };
    record.logicalPreparation = scope;
    record.logicalEnding = false;
    record.preparationKey = scope.scopeId;
    record.preparation = null;
    record.popupHeaderEnabled = scope.policy.headerEnabled;
    const operation = this.prepareReservedFixedSession(record, scope).then(
      (result) => { scope.phase = 'ready'; scope.result = result; return result; },
      (error) => {
        scope.phase = 'unknown';
        throw new ConnectorError('outcome_unknown', String(error.message ?? error), {
          causeKind: error.kind ?? 'connector_failure', tabId: record.tabId, scopeId: scope.scopeId,
        });
      },
    );
    scope.pending = operation;
    return operation;
  }
  async prepareReservedFixedSession(record, scope) {
    const prepared = await this.tabPreparation.prepare(
      { owner: record.owner, generation: record.generation }, record.tabId);
    if (!this.fixedSessionCurrent(record, scope))
      throw new ConnectorError('claim_revoked', 'fixed preparation ended during tab normalization');
    const tab = await this.metadata(prepared.tab);
    if (!tab || tab.id !== record.tabId)
      throw new ConnectorError('target_unavailable', 'fixed preparation returned no exact tab metadata');
    if (!this.fixedSessionCurrent(record, scope))
      throw new ConnectorError('claim_revoked', 'fixed preparation ended during metadata');
    record.headerScope = { claim: scope.scopeId, generation: record.generation,
      owner: record.owner, tabId: record.tabId };
    record.headerCleanupPromise = null;
    const headers = await this.headers.setScopedHeaders(
      { record, scope }, scope.wireContext.hostSessionId,
      scope.policy.headerEnabled ? scope.policy.headers : null);
    if (!this.fixedSessionCurrent(record, scope))
      throw new ConnectorError('claim_revoked', 'fixed preparation ended during header policy');
    scope.uiStarted = true;
    const ui = await this.fixedUi.prepare(record, scope, scope.uiCapture, scope.wireContext);
    if (!this.fixedSessionCurrent(record, scope))
      throw new ConnectorError('claim_revoked', 'fixed preparation ended during UI publication');
    const fixed = await this.claimPreparation.prepare(record, scope.policy);
    if (!this.fixedSessionCurrent(record, scope))
      throw new ConnectorError('claim_revoked', 'fixed preparation ended before acknowledgement');
    return { tab, sessionOnly: true, preparation: { scopeId: scope.scopeId,
      foreignInstalled: fixed.foreignInstalled, popupInstalled: fixed.popupInstalled, headers, ui } };
  }
  fixedSessionScope(owner, captured, cleanup = false) {
    const record = this.records.get(captured.tabId);
    const scope = record?.logicalPreparation;
    if (!record || record.owner !== owner || record.generation !== this.generation
      || scope?.kind !== 'session' || scope.scopeId !== captured.scopeId
      || scope.wireContext.hostSessionId !== captured.wireContext.hostSessionId
      || (!cleanup && (scope.phase !== 'ready' || !this.fixedSessionCurrent(record, scope))))
      throw new ConnectorError('preparation_unavailable', 'fixed session scope is stale or belongs to another resource');
    return { record, scope };
  }
  async invokeFixedSession(owner, params, wireContext) {
    const captured = captureSessionScope(params, wireContext, true);
    const { record, scope } = this.fixedSessionScope(owner, captured);
    const configureEpoch = captured.ui.operation === 'configure'
      && BigInt(captured.ui.ownerEpoch) > BigInt(scope.uiCapture.ownerEpoch);
    if (!sameSessionContext(scope.wireContext, captured.wireContext) && !configureEpoch)
      throw new ConnectorError('preparation_unavailable', 'fixed UI requires its captured context or a newer configuration epoch');
    const ui = await this.fixedUi.invoke(record, scope, captured.ui, captured.wireContext);
    return { tabId: record.tabId, scopeId: scope.scopeId, ui };
  }
  clearFixedSession(owner, params, wireContext) {
    const captured = captureSessionScope(params, wireContext);
    const { record, scope } = this.fixedSessionScope(owner, captured, true);
    return this.stopFixedSession(record, scope);
  }
  createFixedSessionPopup(owner, params, wireContext) {
    const captured = captureSessionScope(params, wireContext);
    const { record, scope } = this.fixedSessionScope(owner, captured);
    if (!sameSessionContext(scope.wireContext, captured.wireContext))
      throw new ConnectorError('preparation_unavailable', 'popup creation requires its captured fixed session context');
    return this.createTab(owner, {}, { record, logicalScope: scope });
  }
  stopFixedSession(record, scope) {
    if (scope.clearPromise) return scope.clearPromise;
    scope.ending = true;
    record.logicalEnding = true;
    const operation = (async () => {
      if (scope.pending) await Promise.allSettled([scope.pending]);
      const results = await Promise.allSettled([
        this.claimPreparation.stop(record, { gone: record.physicalGone }),
        this.clearRecordHeaders(record),
        this.fixedUi.stop(record, scope),
      ]);
      if (results.some((result) => result.status === 'rejected')
        || !this.claimPreparation.cleanupConfirmed(record)
        || (record.headerScope && !this.headers.statusForClaim(record.headerScope).cleanupConfirmed)
        || results[2].value?.cleanupConfirmed !== true) {
        scope.phase = 'cleanup_unknown';
        this.emitFixedSessionCleanup(record, scope, false);
        throw new ConnectorError('outcome_unknown', 'fixed session cleanup remains unconfirmed',
          { tabId: record.tabId, scopeId: scope.scopeId });
      }
      return this.completeFixedSessionCleanup(record, scope);
    })();
    scope.clearPromise = operation;
    void operation.catch(() => {});
    return operation;
  }
  completeFixedSessionCleanup(record, scope) {
    scope.cleanupConfirmed = true;
    scope.phase = 'cleared';
    this.emitFixedSessionCleanup(record, scope, true);
    if (record.logicalPreparation === scope) {
      record.logicalPreparation = null;
      record.preparation = null;
      record.preparationKey = null;
      if (record.headerScope?.claim === scope.scopeId
        && this.headers.statusForClaim(record.headerScope).cleanupConfirmed) {
        record.headerScope = null;
        record.headerCleanupPromise = null;
      }
    }
    this.retire(record);
    return { tabId: record.tabId, scopeId: scope.scopeId, cleanupConfirmed: true };
  }
  recoverFixedSessionGone(record, scope) {
    if (record.tabRemoved !== true || !scope?.ending
      || !this.fixedSessionCurrent(record, scope, 'cleanup')) return Promise.resolve(false);
    if (scope.goneRecovery) return scope.goneRecovery;
    const operation = (async () => {
      if (scope.clearPromise) await Promise.allSettled([scope.clearPromise]);
      if (!this.fixedSessionCurrent(record, scope, 'cleanup')) return false;
      // Tab destruction proves old page effects absent, never that extension
      // DNR rules were removed. An actual prior/reconcile ACK must prove those.
      if (record.headerScope && !this.headers.statusForClaim(record.headerScope).cleanupConfirmed) {
        this.emitFixedSessionCleanup(record, scope, false);
        return false;
      }
      const [fixed, ui] = await Promise.allSettled([
        this.claimPreparation.stop(record, { gone: true }),
        this.fixedUi.stop(record, scope),
      ]);
      if (fixed.status !== 'fulfilled' || ui.status !== 'fulfilled'
        || !this.claimPreparation.cleanupConfirmed(record) || ui.value.cleanupConfirmed !== true
        || !this.fixedSessionCurrent(record, scope, 'cleanup')
        || (record.headerScope && !this.headers.statusForClaim(record.headerScope).cleanupConfirmed))
        return false;
      this.completeFixedSessionCleanup(record, scope);
      return true;
    })();
    scope.goneRecovery = operation;
    void operation.finally(() => {
      if (scope.goneRecovery === operation) scope.goneRecovery = null;
    }).catch(() => {});
    return operation;
  }
  emitFixedSessionCleanup(record, scope, cleanupConfirmed) {
    this.emit({ kind: 'session_preparation_cleanup', protocol: 1,
      generation: record.generation, owner: record.owner, tabId: record.tabId,
      scopeId: scope.scopeId, cleanupConfirmed, wireContext: scope.wireContext });
  }
  refreshFixedSessionUi(tabId) {
    const record = this.records.get(tabId);
    const scope = record?.logicalPreparation;
    if (!scope?.uiStarted || !this.fixedSessionCurrent(record, scope)) return;
    // This is continuation of the admitted fixed resource. The service retains
    // every actual Chrome promise in this scope; it does not create an Agent run.
    void this.fixedUi.refresh(record, scope).catch(() => {});
  }
  // Internal trusted Host seam. This is intentionally separate from prepareUserTab:
  // normalizing a new-tab page is also used before document Origin admission.
  captureLogicalPreparation(record, value) {
    const wire = value?.wireContext;
    const document = value?.document;
    const nonempty = (text) =>
      typeof text === 'string' && text.trim().length > 0 && text.length <= 4096;
    if (
      !nonempty(wire?.hostSessionId) ||
      !nonempty(wire?.hostTurnId) ||
      typeof value?.popupEnabled !== 'boolean' ||
      typeof value?.headerEnabled !== 'boolean' ||
      !nonempty(document?.frameId) ||
      !nonempty(document?.loaderId) ||
      typeof document?.url !== 'string'
    )
      throw new ConnectorError(
        'invalid_request',
        'full preparation requires captured Host context, policy and current document proof',
      );
    let expandedHeaders;
    try {
      expandedHeaders = validateExpandedHeaders(value.headers);
    } catch (error) {
      throw new ConnectorError(error.kind ?? 'invalid_request', String(error.message ?? error));
    }
    const headers = value.headerEnabled ? expandedHeaders : null;
    if (value.headerEnabled && headers.length === 0)
      throw new ConnectorError('invalid_request', 'enabled headers require expanded Host policy');
    const wireContext = Object.freeze({
      hostSessionId: wire.hostSessionId,
      hostTurnId: wire.hostTurnId,
    });
    return Object.freeze({
      wireContext,
      document: Object.freeze({
        frameId: document.frameId,
        loaderId: document.loaderId,
        url: document.url,
      }),
      popupEnabled: value.popupEnabled,
      headerEnabled: value.headerEnabled,
      headers,
      key: JSON.stringify([
        record.generation,
        record.owner,
        record.token,
        wireContext.hostSessionId,
        wireContext.hostTurnId,
      ]),
    });
  }
  logicalPreparationCurrent(record) {
    return (
      (record.logicalPreparation?.kind === 'session'
        ? this.sessionPreparationCurrent(record) : this.live(record)) &&
      !!record.logicalPreparation &&
      !record.preparation?.ending &&
      record.preparationKey === record.logicalPreparation.key
    );
  }
  async checkPreparationDocument(record, scope) {
    const result = await this.cdp(record, { method: 'Page.getFrameTree', params: {} });
    const frame = result?.result?.frameTree?.frame;
    const fragment = Object.prototype.hasOwnProperty.call(frame ?? {}, 'urlFragment')
      ? frame.urlFragment
      : '';
    if (
      !this.live(record) ||
      frame?.id !== scope.document.frameId ||
      frame?.loaderId !== scope.document.loaderId ||
      typeof frame?.url !== 'string' ||
      typeof fragment !== 'string' ||
      (fragment !== '' && !fragment.startsWith('#')) ||
      frame.url + fragment !== scope.document.url
    )
      throw new ConnectorError(
        'document_changed',
        'full preparation document no longer matches the issued Host proof',
      );
  }
  async prepareLogicalClaim(owner, token, capturedPreparation) {
    const record = this.owned(owner, token);
    if (record.logicalPreparation?.kind === 'session')
      throw new ConnectorError('preparation_pending',
        'clear the exact fixed session scope before using the physical preparation frontdoor');
    if (record.state !== 'owned' || !record.attachedAck || !this.live(record))
      throw new ConnectorError('claim_revoked', 'full preparation needs the current owned claim');
    const requested = this.captureLogicalPreparation(record, capturedPreparation);
    const fingerprint = JSON.stringify([
      requested.key,
      requested.document,
      requested.popupEnabled,
      requested.headerEnabled,
      requested.headers,
    ]);
    if (record.logicalPreparationPending) {
      if (record.logicalPreparationPending.fingerprint === fingerprint)
        return record.logicalPreparationPending.promise;
      throw new ConnectorError('preparation_pending', 'another logical preparation is unsettled');
    }
    const pending = { key: requested.key, fingerprint };
    record.logicalPreparationPending = pending;
    const operation = this.prepareReservedLogicalClaim(record, requested).finally(() => {
      if (record.logicalPreparationPending === pending) record.logicalPreparationPending = null;
    });
    pending.promise = operation;
    return operation;
  }
  async prepareReservedLogicalClaim(record, requested) {
    // No fixed script or DNR effect runs until the original engine's actual
    // frame/loader/full URL stamp matches the Host's already admitted document.
    await this.checkPreparationDocument(record, requested);
    const previous = record.logicalPreparation;
    // Persist only lifetime identity in the existing record. Expanded policy
    // stays with this in-flight call and the existing ScopedHeaders owner.
    const scope =
      previous?.key === requested.key
        ? previous
        : Object.freeze({
            key: requested.key,
            wireContext: requested.wireContext,
          });
    if (previous && previous.key !== scope.key) {
      await this.stopRecordPreparation(record);
      if (!this.claimPreparation.cleanupConfirmed(record))
        throw new ConnectorError('outcome_unknown', 'previous logical preparation is not clean');
      if (!this.live(record))
        throw new ConnectorError('claim_revoked', 'claim ended during logical preparation cleanup');
      record.preparation = null;
    }
    record.logicalPreparation = scope;
    record.logicalEnding = false;
    record.preparationKey = scope.key;
    record.popupHeaderEnabled = requested.headerEnabled;
    record.headerScope = this.scope(record);
    record.headerCleanupPromise = null;
    try {
      await this.headers.setScopedHeaders(
        record.token,
        scope.wireContext.hostSessionId,
        requested.headers,
      );
      if (!this.logicalPreparationCurrent(record) || record.logicalPreparation !== scope)
        throw new ConnectorError('claim_revoked', 'logical preparation ended during headers');
      await this.checkPreparationDocument(record, requested);
      const prepared = await this.claimPreparation.prepare(record, requested);
      if (!this.logicalPreparationCurrent(record) || record.logicalPreparation !== scope)
        throw new ConnectorError(
          'claim_revoked',
          'logical preparation ended before acknowledgement',
        );
      return { claim: record.token, ...prepared, preparationKey: scope.key };
    } catch (error) {
      // The submitted policy/script work can survive a failed or cancelled
      // waiter. Existing claim custody, not an invented preparation ACK,
      // carries those effects until their maka cleanup is acknowledged.
      throw new ConnectorError('outcome_unknown', String(error.message ?? error), {
        causeKind: error.kind ?? 'connector_failure',
        custody: this.claimResult(record),
      });
    }
  }
  // Called only after the existing Host has reserved its pending popup creation.
  // The page intent never calls this method and contributes no session/turn proof.
  createPopupTab(owner, token, capturedWireContext) {
    const record = this.owned(owner, token);
    const scope = record.logicalPreparation;
    if (scope?.kind === 'session')
      throw new ConnectorError('preparation_pending', 'fixed session popups require their exact logical receipt');
    if (
      !scope ||
      !this.logicalPreparationCurrent(record) ||
      scope.wireContext.hostSessionId !== capturedWireContext?.hostSessionId ||
      scope.wireContext.hostTurnId !== capturedWireContext?.hostTurnId
    )
      throw new ConnectorError('claim_revoked', 'popup source logical scope is no longer current');
    return this.createTab(owner, {}, { record, logicalScope: scope });
  }
  async prepareAttachment(record, capturedPreparation) {
    // A new unattached full-preparation path needs a Chrome document-ID DTO.
    // It is not inferred from a URL or enabled by ordinary metadata attachment.
    if (capturedPreparation !== undefined)
      throw new ConnectorError(
        'unsupported',
        'unattached full preparation needs admitted Chrome document identity',
      );
    return super.prepareAttachment(record);
  }
  stopRecordPreparation(record, options) {
    if (record.logicalPreparation?.kind === 'session')
      return this.stopFixedSession(record, record.logicalPreparation);
    record.logicalEnding = true;
    return this.claimPreparation.stop(record, options);
  }
  attachmentCleanupConfirmed(record) {
    return (
      this.claimPreparation.cleanupConfirmed(record) &&
      (record.logicalPreparation?.kind !== 'session' || record.logicalPreparation.cleanupConfirmed) &&
      (!record.headerScope || this.headers.statusForClaim(record.headerScope).cleanupConfirmed)
    );
  }
  async cleanupAttachment(record) {
    const results = await Promise.allSettled([
      this.stopRecordPreparation(record),
      this.clearRecordHeaders(record),
    ]);
    if (
      results.some((result) => result.status === 'rejected') ||
      !this.attachmentCleanupConfirmed(record)
    )
      throw new ConnectorError('outcome_unknown', 'fixed preparation cleanup is unconfirmed');
    return { cleanupConfirmed: true };
  }
  cleanupProven(record) {
    return super.cleanupProven(record) && (this.claimPreparation?.cleanupConfirmed(record) ?? true)
      && (record.logicalPreparation?.kind !== 'session' || record.logicalPreparation.cleanupConfirmed);
  }
  retire(record) {
    const fixedScope = record.logicalPreparation;
    if (fixedScope?.kind === 'session' && fixedScope.ending && record.tabRemoved)
      void this.recoverFixedSessionGone(record, fixedScope).catch(() => {});
    const logicalActive = this.sessionPreparationCurrent(record);
    if (
      record.preparation &&
      !logicalActive &&
      (record.ending || record.revoked || record.physicalGone || record.detachedAck) &&
      !this.claimPreparation.cleanupConfirmed(record)
    ) {
      void this.stopRecordPreparation(record, { gone: record.physicalGone === true }).catch(
        () => {},
      );
      return;
    }
    if (
      !logicalActive &&
      !record.attachedAck &&
      record.attachSettled &&
      record.ending &&
      this.attachmentCleanupConfirmed(record)
    ) {
      if (record.logicalLease && !record.tabRemoved && !record.physicalGone) {
        super.retire(record);
        this.orphanLogicalRecord(record);
        return;
      }
      if (this.records.get(record.tabId) === record) this.records.delete(record.tabId);
      this.claims.delete(record.token);
      return;
    }
    super.retire(record);
    this.orphanLogicalRecord(record);
  }
  onDetach(source, reason) {
    const record = this.recordForSource(source);
    if (record?.preparation && record.logicalPreparation?.kind !== 'session')
      void this.stopRecordPreparation(record).catch(() => {});
    super.onDetach(source, reason);
  }
  onRemoved(id) {
    const record = this.records.get(id);
    const projected = record?.logicalLease;
    if (record) delete record.logicalLease;
    const scope = record?.logicalPreparation;
    if (record?.preparation || record?.logicalPreparation?.kind === 'session')
      void this.stopRecordPreparation(record, { gone: true }).catch(() => {});
    super.onRemoved(id);
    if (record && !record.physical) this.retire(record);
    if (scope?.kind === 'session') void this.recoverFixedSessionGone(record, scope).catch(() => {});
    if (projected && this.logicalInitialized) void this.persistLogicalTabs().catch(() => {});
  }
  cleanupIdentity(record, operation) {
    return Object.freeze({
      claim: record.token,
      tabId: record.tabId,
      ...(typeof record.targetId === 'string' && record.targetId
        ? { targetId: record.targetId }
        : {}),
      operation,
    });
  }
  canonicalPhysicalFailureProof(error, issued) {
    // This error is the rejection of the exact super.detach/closeTab call below.
    // Only PreparedBrowserConnector's direct header-cleanup error can carry its
    // actual physical result. Never traverse arbitrary nested peer error JSON.
    if (
      !(error instanceof ConnectorError) ||
      error.kind !== 'outcome_unknown' ||
      typeof error.details?.headerError !== 'string'
    )
      return undefined;
    const proof = error.details.physicalProof;
    if (!proof || typeof proof !== 'object' || Array.isArray(proof)) return undefined;
    for (const key of ['claim', 'tabId', 'targetId'])
      if (Object.prototype.hasOwnProperty.call(proof, key) && proof[key] !== issued[key])
        return undefined;
    const detached =
      issued.operation === 'detach' &&
      proof.detached === true &&
      !Object.prototype.hasOwnProperty.call(proof, 'closed') &&
      ['detach_ack', 'detach_event', 'tab_removed'].includes(proof.proof);
    const closed =
      issued.operation === 'close' &&
      proof.closed === true &&
      !Object.prototype.hasOwnProperty.call(proof, 'detached') &&
      ['close_ack', 'tab_removed'].includes(proof.proof);
    if (!detached && !closed) return undefined;
    return {
      ...(detached ? { detached: true } : { closed: true }),
      proof: proof.proof,
      claim: issued.claim,
      tabId: issued.tabId,
      ...(issued.targetId ? { targetId: issued.targetId } : {}),
    };
  }
  async withPreparationCleanup(record, physical, issued) {
    const preparation = this.stopRecordPreparation(record);
    const [result, cleanup] = await Promise.allSettled([physical, preparation]);
    if (cleanup.status === 'rejected' || !this.claimPreparation.cleanupConfirmed(record)) {
      const recovered =
        result.status === 'rejected'
          ? this.canonicalPhysicalFailureProof(result.reason, issued)
          : undefined;
      throw new ConnectorError(
        'outcome_unknown',
        'physical cleanup and fixed preparation have separate proof',
        {
          ...(result.status === 'fulfilled' ? { physicalProof: result.value } : {}),
          ...(recovered
            ? { physicalProof: recovered, headerError: result.reason.details.headerError }
            : {}),
          ...(result.status === 'rejected' ? { physicalError: String(result.reason) } : {}),
          preparationError:
            cleanup.status === 'rejected'
              ? String(cleanup.reason)
              : 'fixed preparation cleanup is unconfirmed',
        },
      );
    }
    if (result.status === 'rejected') throw result.reason;
    return { ...result.value, preparationCleanupConfirmed: true };
  }
  detach(record) {
    if (this.records.get(record.tabId) !== record
      || this.claims.get(record.physical?.token) !== record)
      throw new ConnectorError('claim_unavailable', 'cleanup no longer names the current exact physical record');
    if (!record.physical)
      throw new ConnectorError('claim_unavailable', 'logical preparation cannot detach a debugger');
    if (record.logicalPreparation?.kind === 'session') return super.detach(record);
    const issued = this.cleanupIdentity(record, 'detach');
    const physical = super.detach(record);
    return record.preparation ? this.withPreparationCleanup(record, physical, issued) : physical;
  }
  closeTab(record) {
    if (!record.physical?.attachedAck || !this.live(record) || record.state !== 'owned')
      throw new ConnectorError('claim_revoked', 'explicit close requires a current owned physical claim');
    const issued = this.cleanupIdentity(record, 'close');
    const physical = super.closeTab(record);
    return record.preparation || record.logicalPreparation?.kind === 'session'
      ? this.withPreparationCleanup(record, physical, issued) : physical;
  }
  async closeOwner(owner) {
    const records = [...this.records.values()].filter((record) => record.owner === owner);
    const preparations = records.map((record) => this.stopRecordPreparation(record));
    const physical = super.closeOwner(owner);
    const [physicalResult, prepared] = await Promise.allSettled([
      physical, Promise.allSettled(preparations),
    ]);
    for (const record of records) this.retire(record);
    const remaining = [...this.records.values()].filter((record) => record.owner === owner);
    const pendingAttachments = remaining.filter((record) =>
      record.physical && !record.attachSettled).length;
    const unconfirmedClaims = remaining.filter((record) => !this.cleanupProven(record)).length;
    const headers = this.headers.statusForOwner(owner);
    const result = physicalResult.status === 'fulfilled' ? physicalResult.value : {};
    const diagnostics = [...(result.diagnostics ?? []),
      ...(physicalResult.status === 'rejected' ? [String(physicalResult.reason)] : []),
      ...(prepared.status === 'fulfilled' ? prepared.value
        .filter((entry) => entry.status === 'rejected').map((entry) => String(entry.reason)) : [])];
    const logicalRetained = records.filter((record) => record.logicalLease && !record.physical
      && this.attachmentCleanupConfirmed(record)).map((record) => record.logicalLease);
    if (this.logicalInitialized) {
      for (const record of records) this.orphanLogicalRecord(record);
      for (const [token, creation] of this.creations) {
        const record = this.records.get(creation.tabId);
        if (creation.owner === owner && creation.settled && record?.logicalLease
          && !record.physical && this.attachmentCleanupConfirmed(record))
          this.creations.delete(token);
      }
      await this.persistLogicalTabs();
    }
    return {
      ...result,
      logicalRetained,
      cleanupConfirmed:
        pendingAttachments === 0 && unconfirmedClaims === 0 && headers.cleanupConfirmed
        && ![...this.creations.values()].some((receipt) => receipt.owner === owner && !receipt.closed
          && !this.records.get(receipt.tabId)?.logicalLease),
      pendingAttachments, unconfirmedClaims,
      scopedHeadersCleanupConfirmed: headers.cleanupConfirmed,
      diagnostics,
    };
  }
  async metadata(tab) {
    const result = await super.metadata(tab);
    if (!result) return result;
    result.providerTabId = String(tab.id);
    if (Number.isFinite(tab.lastAccessed) && tab.lastAccessed > 0)
      result.lastOpened = new Date(tab.lastAccessed).toISOString();
    if (typeof tab.pendingUrl === 'string') result.pendingUrl = tab.pendingUrl;
    if (typeof tab.active === 'boolean') result.active = tab.active;
    return result;
  }
  admittedTab(owner, id, expectedGeneration) {
    if (this.generation !== expectedGeneration || !this.accepting || this.closedOwners.has(owner))
      throw new ConnectorError('owner_closed', 'Host admission owner is no longer active');
    const record = this.records.get(id);
    if (
      record &&
      (record.owner !== owner ||
        record.generation !== this.generation ||
        !this.resourceLive(record) ||
        (record.physical && (!this.live(record) || record.state !== 'owned')))
    )
      throw new ConnectorError(
        'tab_busy',
        'a competing claim or uncertain cleanup still owns the tab',
      );
    const creation = [...this.creations.values()].find(
      (receipt) => receipt.tabId === id && !receipt.closed,
    );
    if (
      creation &&
      (creation.owner !== owner || creation.generation !== this.generation || creation.closeStarted)
    )
      throw new ConnectorError('tab_busy', 'another client created this tab');
  }
  createdScope(owner, token) {
    if (typeof token !== 'string')
      throw new ConnectorError('creation_required', 'exact creation receipt is required');
    const receipt = this.creations.get(token);
    if (
      !this.accepting ||
      this.closedOwners.has(owner) ||
      !receipt ||
      receipt.closed ||
      receipt.closeStarted ||
      receipt.owner !== owner ||
      receipt.generation !== this.generation ||
      !Number.isSafeInteger(receipt.tabId)
    )
      throw new ConnectorError(
        'creation_unavailable',
        'creation receipt does not belong to this active owner and generation',
      );
    if (receipt.logicalLeaseId) {
      const record = this.records.get(receipt.tabId);
      if (record?.owner !== owner || record.generation !== this.generation
        || record.logicalLease?.logicalLeaseId !== receipt.logicalLeaseId
        || record.logicalLease.hostSessionId !== receipt.logicalHostSessionId)
        throw new ConnectorError('creation_unavailable', 'creation belongs to an earlier logical lease');
    }
    return Object.freeze({
      creation: token,
      owner,
      generation: receipt.generation,
      tabId: receipt.tabId,
    });
  }
  currentCreationScope(scope) {
    if (!scope || typeof scope !== 'object')
      throw new ConnectorError('creation_required', 'admitted creation scope is required');
    const current = this.createdScope(scope.owner, scope.creation);
    if (scope.generation !== current.generation || scope.tabId !== current.tabId)
      throw new ConnectorError(
        'creation_unavailable',
        'creation scope changed before extension presentation',
      );
    return current;
  }
  async dispatchPrepared(owner, method, params, wireContext) {
    try {
      switch (method) {
        case 'readUserTab':
          return await this.readUserTabContext(owner, params, wireContext);
        case 'userHistory': {
          captureSessionContext(wireContext);
          if (!this.accepting || !this.generation || this.closedOwners.has(owner))
            throw new ConnectorError('owner_closed', 'history requires the current captured Host owner');
          const generation = this.generation;
          const items = await userHistory(this.chrome, params);
          if (!this.accepting || this.generation !== generation || this.closedOwners.has(owner))
            throw new ConnectorError('owner_closed', 'history owner ended before its response');
          return { items };
        }
        case 'prepareSessionTab':
          return await this.prepareFixedSession(owner, params, wireContext);
        case 'sessionUi':
          return await this.invokeFixedSession(owner, params, wireContext);
        case 'clearSessionPreparation':
          return await this.clearFixedSession(owner, params, wireContext);
        case 'createSessionPopupTab':
          return await this.createFixedSessionPopup(owner, params, wireContext);
        case 'prepareClaim': {
          const exactKeys = (value, keys) =>
            value &&
            typeof value === 'object' &&
            !Array.isArray(value) &&
            Object.keys(value).length === keys.length &&
            keys.every((key) => Object.prototype.hasOwnProperty.call(value, key));
          if (
            !exactKeys(params, ['claim', 'document', 'policy']) ||
            !exactKeys(params.document, ['frameId', 'loaderId', 'url']) ||
            !exactKeys(params.policy, ['popupEnabled', 'headerEnabled', 'headers']) ||
            !Array.isArray(params.policy.headers)
          )
            throw new ConnectorError(
              'invalid_request',
              'prepareClaim requires only exact claim, document and policy fields',
            );
          // Only the extension envelope supplies captured Host context. Neither params
          // nor the page runtime bridge is consulted for session/turn metadata.
          return await this.prepareLogicalClaim(owner, params.claim, {
            wireContext,
            document: params.document,
            ...params.policy,
          });
        }
        case 'markTab': {
          if (
            !exactFields(params, ['claim', 'status']) ||
            !['handoff', 'deliverable'].includes(params.status)
          )
            throw new ConnectorError(
              'invalid_request',
              'markTab requires only its exact claim and supported keep status',
            );
          const record = this.owned(owner, params.claim);
          if (record.state !== 'owned' || !record.attachedAck || !this.live(record))
            throw new ConnectorError('claim_revoked', 'markTab needs the current owned claim');
          // The trusted envelope, never params, supplies the already prepared
          // logical Host scope. The Host alone retains the resulting mark intent.
          const captured = captureSessionContext(wireContext);
          const scope = record.logicalPreparation;
          if (
            !scope ||
            !this.logicalPreparationCurrent(record) ||
            !sameSessionContext(scope.wireContext, captured) ||
            (scope.kind === 'session' &&
              (scope.phase !== 'ready' || !this.fixedSessionCurrent(record, scope)))
          )
            throw new ConnectorError(
              'claim_revoked',
              'markTab logical scope is no longer current for this Host turn',
            );
          return { marked: true, tabId: record.tabId, status: params.status };
        }
        case 'createPopupTab':
          if (
            Object.keys(params).length !== 1 ||
            !Object.prototype.hasOwnProperty.call(params, 'claim')
          )
            throw new ConnectorError(
              'invalid_request',
              'createPopupTab requires only its exact opener claim',
            );
          return await this.createPopupTab(owner, params.claim, wireContext);
        case 'muteCreatedTab':
          return await this.presentation.muteCreatedIfInactive(
            this.createdScope(owner, params.creation),
          );
        case 'unmuteCreatedTabIfActive':
          return await this.presentation.unmuteCreatedIfActiveAndOwnExtension(
            this.createdScope(owner, params.creation),
          );
        case 'ensureCreatedTabGroup':
          return await this.presentation.ensureCreatedTabGroup(
            this.createdScope(owner, params.creation),
            params.presentation ?? {},
          );
        case 'updateCreatedTabGroup':
          return await this.presentation.updateManagedGroup(
            this.createdScope(owner, params.creation),
            params.group,
            params.presentation ?? {},
          );
        case 'releaseCreatedTabGroup':
          return await this.presentation.releaseCreatedTabGroup(
            this.createdScope(owner, params.creation),
            params.group,
          );
        default:
          return await super.dispatch(owner, method, params, wireContext);
      }
    } catch (error) {
      if (error instanceof CreatedTabPresentationError)
        throw new ConnectorError(error.kind, error.message, error.details);
      throw error;
    }
  }
  async onActivated(info) {
    if (!Number.isSafeInteger(info?.tabId)) return;
    for (const record of this.records.values()) this.refreshFixedSessionUi(record.tabId);
    const sequence = ++this.activationSequence;
    const generation = this.generation;
    for (const receipt of this.creations.values()) {
      if (receipt.tabId !== info.tabId || receipt.closed) continue;
      let scope;
      try {
        scope = this.createdScope(receipt.owner, receipt.token);
      } catch {
        continue;
      }
      // This observes actual Chrome activation, never creates physical focus or a logical turn.
      void this.presentation.unmuteCreatedIfActiveAndOwnExtension(scope).catch(() => {});
    }
    let activeTabs;
    try {
      activeTabs = await this.chrome.tabs.query({ active: true });
    } catch (error) {
      if (sequence !== this.activationSequence || generation !== this.generation || !this.accepting)
        return;
      for (const record of this.records.values())
        if (record.state === 'owned' && record.attachedAck && this.live(record))
          this.emit({
            kind: 'tab_state_unknown',
            protocol: 1,
            generation: record.generation,
            owner: record.owner,
            claim: record.token,
            tabId: record.tabId,
            error: { kind: 'chrome_rejected', message: String(error?.message ?? error) },
          });
      return;
    }
    if (sequence !== this.activationSequence || generation !== this.generation || !this.accepting)
      return;
    const active = new Map(
      activeTabs
        .filter((tab) => Number.isSafeInteger(tab.id) && tab.id >= 0)
        .map((tab) => [tab.id, tab]),
    );
    for (const record of this.records.values())
      if (record.state === 'owned' && record.attachedAck && this.live(record)) {
        const tab = active.get(record.tabId);
        this.emit({
          kind: 'tab_state_changed',
          protocol: 1,
          generation: record.generation,
          owner: record.owner,
          claim: record.token,
          tabId: record.tabId,
          ...(Number.isSafeInteger(tab?.windowId) ? { windowId: tab.windowId } : {}),
          active: !!tab,
        });
      }
  }
}
