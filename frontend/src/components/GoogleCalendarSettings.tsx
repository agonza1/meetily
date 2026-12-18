'use client';

import React, { useCallback, useEffect, useRef, useState } from 'react';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/switch';

type CalendarView = {
  configured: boolean;
  connected: boolean;
  cleanupPending: boolean;
  account: string | null;
  enabled: boolean;
  selected: string[];
  calendars: { id: string; summary: string; primary: boolean; accessRole: string }[];
  problem: string | null;
  recovery: 'keychain' | 'reconnect' | null;
};

export function GoogleCalendarSettings({
  onboarding = false,
  onBusyChange,
}: { onboarding?: boolean; onBusyChange?: (busy: boolean) => void } = {}) {
  const [view, setView] = useState<CalendarView>();
  const [message, setMessage] = useState('');
  const [operation, setOperation] = useState<'connect' | 'update' | 'status' | null>(null);
  const busy = operation !== null;
  const pending = useRef(false);
  const available = typeof navigator !== 'undefined' && navigator.platform.startsWith('Mac') && isTauri();
  const act = useCallback(async (action: () => Promise<void>, kind: 'connect' | 'update' | 'status' = 'update') => {
    if (pending.current) return;
    pending.current = true;
    setOperation(kind);
    if (kind !== 'status') onBusyChange?.(true);
    setMessage('');
    try { await action(); }
    catch (error) { setMessage(typeof error === 'string' ? error : 'Calendar settings could not be updated.'); }
    finally {
      pending.current = false;
      setOperation(null);
      if (kind !== 'status') onBusyChange?.(false);
    }
  }, [onBusyChange]);
  const recheck = useCallback(() => act(async () => {
    setView(await invoke<CalendarView>('google_calendar_status'));
  }, 'status'), [act]);
  useEffect(() => { if (available) void recheck(); }, [available, recheck]);
  if (!available || (onboarding && !view?.configured)) return null;

  function save(enabled: boolean, selected: string[]) {
    void act(async () => {
      await invoke('google_calendar_select', { enabled, selected });
      setView(current => current && { ...current, enabled, selected });
    });
  }

  const missing = view?.problem ? [] : view?.selected.filter(id => !view.calendars.some(calendar => calendar.id === id)) ?? [];
  const status = operation === 'connect'
    ? 'Approve read-only Calendar access in your browser, then return to Meetily.'
    : message || view?.problem;
  return (
    <section aria-label="Google Calendar" className="space-y-3 rounded-lg border bg-background p-4">
      <h4 className="font-medium">Google Calendar{onboarding ? " (optional)" : ""}</h4>
      <p className="text-sm text-muted-foreground">
        Use upcoming or in-progress events to name recordings. Google grants read-only access;
        Meetily reads events only from the calendars you select and never edits them.
      </p>
      {view?.configured === false && <p className="text-sm">Google Calendar is unavailable in this build.</p>}
      {view?.connected && !view.problem && view.configured && (
        <p className="break-all text-sm">Connected{view.account ? ` as ${view.account}` : ''}</p>
      )}
      {view?.connected && (
        <>
          <label className="flex items-center gap-3 text-sm">
            <Switch checked={view.enabled} disabled={busy} onCheckedChange={enabled => save(enabled, view.selected)} />
            Use calendar titles
          </label>
          {!view.problem && <fieldset disabled={busy} className={onboarding ? "max-h-40 space-y-2 overflow-y-auto" : "space-y-2"}>
            <legend className="mb-2 text-sm font-medium">Calendars</legend>
            {view.calendars.map(calendar => (
              <label key={calendar.id} className="flex items-center gap-2 text-sm">
                <input type="checkbox" checked={view.selected.includes(calendar.id)} onChange={event =>
                  save(view.enabled, event.currentTarget.checked
                    ? [...view.selected, calendar.id]
                    : view.selected.filter(id => id !== calendar.id))} />
                {calendar.summary}{calendar.primary ? ' (primary)' : ''}
              </label>
            ))}
            {missing.map(id => (
              <label key={id} className="flex items-center gap-2 break-all text-sm">
                <input type="checkbox" checked onChange={() => save(view.enabled, view.selected.filter(item => item !== id))} />
                Unavailable calendar ({id})
              </label>
            ))}
          </fieldset>}
          {view.selected.length === 0 && (
            <p className="text-sm text-muted-foreground">Select at least one calendar to use event titles.</p>
          )}
        </>
      )}
      {status && <p role="status" className="text-sm">{status}</p>}
      <div className="flex flex-wrap gap-2">
        {view?.configured && view.recovery === 'keychain' && (
          <Button disabled={busy} onClick={() => void act(async () => {
            setView(await invoke<CalendarView>('google_calendar_restore_keychain'));
          })}>Restore Calendar access</Button>
        )}
        {view?.configured && !view.cleanupPending && (!view.connected || view.recovery === 'reconnect') && (
          <Button disabled={busy} onClick={() => void act(async () => {
            setView(await invoke<CalendarView>('google_calendar_connect'));
          }, 'connect')}>{view.connected ? 'Reconnect Google Calendar' : 'Connect Google Calendar'}</Button>
        )}
        <Button variant="outline" disabled={busy} onClick={() => void recheck()}>Recheck</Button>
        {(view?.connected || view?.cleanupPending) && <Button variant="outline" disabled={busy} onClick={() => void act(async () => {
          try {
            const revoked = await invoke<boolean>('google_calendar_disconnect');
            if (!revoked) setMessage('Disconnected locally. You can also remove access in your Google Account.');
          } finally {
            setView(await invoke<CalendarView>('google_calendar_status'));
          }
        })}>{view.cleanupPending ? 'Retry removing credential' : 'Disconnect'}</Button>}
      </div>
    </section>
  );
}
