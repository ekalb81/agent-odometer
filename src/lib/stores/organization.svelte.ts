import { getOrganizationSummaries, listOrganizationTags, getOrganizationRecoveryState } from '../ipc';
import type { OrganizationSummary } from '../types';

let summaries = $state<Record<string, OrganizationSummary>>({});
let busy = $state(false);
let error = $state<string | null>(null);
let tagLabels = $state<string[]>([]);
let recoveryUnrestored = $state(false);
let generation = 0;
let epoch = $state(0);
let editSequence = 0;
const edits = new Map<string, number>();
let loadedKeys = new Set<string>();
let metadataLoaded = false;

function sameIdentity(left: OrganizationSummary, right: OrganizationSummary) {
  return left.identity.session_key === right.identity.session_key
    && left.identity.fingerprint === right.identity.fingerprint
    && left.identity.anchor === right.identity.anchor;
}

export const organizationStore = {
  get summaries() { return summaries; },
  get busy() { return busy; },
  get error() { return error; },
  get tagLabels() { return tagLabels; },
  get recoveryUnrestored() { return recoveryUnrestored; },
  get epoch() { return epoch; },
  invalidate(reason: string) { generation++; epoch++; busy = false; summaries = {}; tagLabels = []; edits.clear(); loadedKeys = new Set(); metadataLoaded = false; error = reason; },
  update(summary: OrganizationSummary, requestEpoch: number) {
    const current = summaries[summary.identity.session_key];
    if (requestEpoch !== epoch || (current && (!sameIdentity(current, summary) || current.revision > summary.revision))) return false;
    edits.set(summary.identity.session_key, ++editSequence);
    summaries = { ...summaries, [summary.identity.session_key]: summary };
    loadedKeys.add(summary.identity.session_key);
    tagLabels = [...new Set([...tagLabels, ...summary.tags])];
    return true;
  },
  async load(keys: string[]) {
    const request = ++generation;
    const startedBeforeEdit = editSequence;
    busy = true; error = null;
    try {
      const next: Record<string, OrganizationSummary> = {};
      // Each IPC/read is bounded; no private note bodies enter this store.
      for (let start = 0; start < keys.length; start += 1000) {
        const rows = await getOrganizationSummaries(keys.slice(start, start + 1000));
        if (request !== generation) return;
        for (const row of rows) next[row.identity.session_key] = row;
      }
      const [labels, recovered] = await Promise.all([listOrganizationTags(), getOrganizationRecoveryState()]);
      if (request === generation) {
        for (const key of keys) {
          if ((edits.get(key) ?? 0) > startedBeforeEdit && summaries[key] && next[key] && sameIdentity(summaries[key], next[key])) next[key] = summaries[key];
        }
        summaries = next;
        loadedKeys = new Set(keys);
        metadataLoaded = true;
        tagLabels = [...new Set([...labels, ...Object.values(next).flatMap(row => row.tags)])];
        recoveryUnrestored = recovered;
      }
    } catch (cause) {
      if (request === generation) {
        summaries = {};
        loadedKeys = new Set();
        metadataLoaded = false;
        error = String(cause);
      }
    } finally { if (request === generation) busy = false; }
  },
  async syncKeys(keys: string[]) {
    if (!metadataLoaded) {
      return this.load(keys);
    }
    const keySet = new Set(keys);
    const toFetch = keys.filter(key => !loadedKeys.has(key));
    const hasRemovals = [...loadedKeys].some(key => !keySet.has(key));
    if (hasRemovals) {
      const pruned: Record<string, OrganizationSummary> = {};
      for (const key of keys) {
        if (summaries[key]) pruned[key] = summaries[key];
      }
      summaries = pruned;
      loadedKeys = new Set(keys.filter(key => loadedKeys.has(key)));
    }
    if (toFetch.length === 0) return;
    const request = ++generation;
    const startedBeforeEdit = editSequence;
    busy = true; error = null;
    try {
      const next: Record<string, OrganizationSummary> = { ...summaries };
      for (let start = 0; start < toFetch.length; start += 1000) {
        const rows = await getOrganizationSummaries(toFetch.slice(start, start + 1000));
        if (request !== generation) return;
        for (const row of rows) next[row.identity.session_key] = row;
      }
      if (request === generation) {
        for (const key of toFetch) {
          if ((edits.get(key) ?? 0) > startedBeforeEdit && summaries[key] && next[key] && sameIdentity(summaries[key], next[key])) next[key] = summaries[key];
        }
        summaries = next;
        loadedKeys = new Set([...loadedKeys, ...toFetch]);
        tagLabels = [...new Set([...tagLabels, ...Object.values(next).flatMap(row => row.tags)])];
      }
    } catch (cause) {
      if (request === generation) { error = String(cause); }
    } finally { if (request === generation) busy = false; }
  },
};
