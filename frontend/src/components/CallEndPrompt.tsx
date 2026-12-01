import { Button } from '@/components/ui/button';

export function CallEndPrompt({ busy, respond }: { busy: boolean; respond: (save: boolean) => void }) {
  return (
    <div className="space-y-2 rounded-lg border bg-background p-2.5">
      <p role="status" className="font-medium">Call may have ended</p>
      <div className="flex flex-wrap gap-2">
        <Button type="button" size="sm" variant="destructive" disabled={busy} onClick={() => respond(true)}>Stop and save</Button>
        <Button type="button" size="sm" variant="outline" disabled={busy} onClick={() => respond(false)}>Keep recording</Button>
      </div>
    </div>
  );
}
