'use client';

import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';

interface Rule {
  id: string;
  heardAs: string;
  corrected: string;
  enabled: boolean;
  revision: number;
}

const emptyRule: Rule = { id: '', heardAs: '', corrected: '', enabled: true, revision: 0 };
const button = 'rounded-lg border px-3 py-1.5 text-sm disabled:opacity-50';

export function GlossarySettings() {
  const [rules, setRules] = useState<Rule[] | null>(null);
  const [draft, setDraft] = useState<Rule | null>(null);
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState('');

  async function load() {
    setRules(await invoke<Rule[]>('glossary_list'));
  }

  async function run(action: () => Promise<void>) {
    setBusy(true);
    setError('');
    try { await action(); }
    catch (reason) { setError(typeof reason === 'string' ? reason : 'Could not update the glossary.'); }
    finally { setBusy(false); }
  }

  useEffect(() => { void run(load); }, []);

  return <section className="mt-6 max-w-3xl space-y-4 rounded-xl border bg-white p-6">
    <div className="space-y-1">
      <h2 className="text-lg font-semibold">Transcript glossary</h2>
      <p className="text-sm text-gray-600">Rules stay in this app profile. They apply when a new transcript is saved, including imports and retranscriptions, not to live captions or earlier meetings.</p>
      <p className="text-sm text-gray-600">Matches ignore case and use exact punctuation and spacing within a passage. Word boundaries use Unicode word characters, not language dictionaries: words within an unseparated run, such as Chinese or Japanese text, will not match on their own.</p>
    </div>
    {error && <p role="alert" className="text-sm text-red-700">{error}</p>}
    <div className="flex gap-2">
      <button type="button" className={button} disabled={busy || !rules || !!draft} onClick={() => setDraft(emptyRule)}>Add rule</button>
      <button type="button" className={button} disabled={busy} onClick={() => void run(async () => { await load(); setDraft(null); })}>Reload</button>
    </div>
    {draft && <form aria-label="Glossary rule" className="space-y-3 rounded-lg border bg-gray-50 p-4" onSubmit={event => {
      event.preventDefault();
      if (busy) return;
      void run(async () => {
        await invoke('glossary_save', { rule: { ...draft, heardAs: draft.heardAs.trim(), corrected: draft.corrected.trim() } });
        setDraft(null);
        await load();
      });
    }}>
      <fieldset disabled={busy} className="space-y-3 text-sm">
        <legend className="font-semibold">{draft.id ? 'Edit rule' : 'New rule'}</legend>
        <label className="block">Heard as<input required maxLength={512} className="mt-1 block w-full rounded border p-2" value={draft.heardAs} onChange={event => setDraft({ ...draft, heardAs: event.target.value })} /></label>
        <label className="block">Corrected term<input required maxLength={512} className="mt-1 block w-full rounded border p-2" value={draft.corrected} onChange={event => setDraft({ ...draft, corrected: event.target.value })} /></label>
        <label className="flex items-center gap-2"><input type="checkbox" checked={draft.enabled} onChange={event => setDraft({ ...draft, enabled: event.target.checked })} /> Enabled</label>
        <div className="flex gap-2">
          <button type="submit" className={`${button} bg-blue-600 text-white`}>Save rule</button>
          <button type="button" className={button} onClick={() => setDraft(null)}>Cancel</button>
        </div>
      </fieldset>
    </form>}
    {rules?.length === 0 && <p className="text-sm text-gray-500">No remembered corrections yet.</p>}
    {!rules && busy && <p role="status" className="text-sm text-gray-500">Loading glossary...</p>}
    <ul className="divide-y">
      {rules?.map(rule => <li key={rule.id} className="flex flex-wrap items-center justify-between gap-2 py-3 text-sm">
        <p className="min-w-0 break-words"><span className="font-medium">{rule.heardAs}</span> to <span className="font-medium">{rule.corrected}</span> <span className="text-gray-500">({rule.enabled ? 'Enabled' : 'Disabled'})</span></p>
        <div className="flex gap-2">
          <button type="button" aria-label={`Edit ${rule.heardAs}`} className={button} disabled={busy || !!draft} onClick={() => setDraft(rule)}>Edit</button>
          <button type="button" aria-label={`Remove ${rule.heardAs}`} className={button} disabled={busy || !!draft} onClick={() => void run(async () => {
            await invoke('glossary_remove', { id: rule.id, revision: rule.revision });
            await load();
          })}>Remove</button>
        </div>
      </li>)}
    </ul>
  </section>;
}
