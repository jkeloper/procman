import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  Dialog,
  DialogContent,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog';
import { Button } from '@/components/ui/button';
import { useToast } from '@/components/Toast';
import { api, type Project } from '@/api/tauri';

interface Props {
  projects: Project[];
}

/**
 * Checks `last_running` on mount; if non-empty and at least one id still
 * exists in the current config, shows a prompt to restart them all.
 */
export function RestorePrompt({ projects }: Props) {
  const [open, setOpen] = useState(false);
  const [items, setItems] = useState<
    Array<{ projectId: string; scriptId: string; label: string }>
  >([]);
  // Run the restore check ONCE per session, on the first projects load.
  // Without this guard, every reorder / scan / config-changed reload
  // re-triggers the prompt because the `projects` reference changes.
  const checkedRef = useRef(false);
  const startedRef = useRef(false);
  const toast = useToast();

  useEffect(() => {
    if (checkedRef.current) return;
    if (projects.length === 0) return;
    checkedRef.current = true;
    (async () => {
      try {
        // WS6 §5: ask the backend for the dependency-ordered restore set so
        // dependees come before dependents. Falls back to the raw set if the
        // ordered command is unavailable (older backend).
        const ids = await invoke<string[]>('last_running_ordered').catch(() =>
          invoke<string[]>('get_last_running'),
        );
        if (!ids || ids.length === 0) return;
        // Resolve ids → project/script names, preserving the backend order.
        const resolved: typeof items = [];
        for (const id of ids) {
          for (const p of projects) {
            const s = p.scripts.find((s) => s.id === id);
            if (s) {
              resolved.push({
                projectId: p.id,
                scriptId: s.id,
                label: `${p.name}/${s.name}`,
              });
              break;
            }
          }
        }
        if (resolved.length > 0) {
          setItems(resolved);
          setOpen(true);
        } else {
          // All stale → clear
          await invoke('clear_last_running');
        }
      } catch (e) {
        console.error('restore check failed:', e);
      }
    })();
  }, [projects]);

  async function restoreAll() {
    // The button takes a second click while the dialog closes.
    if (startedRef.current) return;
    startedRef.current = true;
    setOpen(false);
    // Clear before spawning so transient status events don't re-add the
    // same set. Each successful spawn will re-mark itself via useProcessStatus.
    await invoke('clear_last_running').catch(() => {});
    // WS6 §5: fire all spawns concurrently instead of awaiting each in turn.
    // `items` is already dependency-ordered (dependees first), and the
    // backend gates each spawn on its deps' readiness independently — so a
    // dependent that needs a 30s readiness wait no longer stalls every other
    // independent script behind it.
    for (const it of items) {
      api
        .spawnProcess(it.projectId, it.scriptId)
        .catch((e) => toast.error(`${it.label}: ${e?.message ?? e}`));
    }
  }

  async function dismiss() {
    await invoke('clear_last_running').catch(() => {});
    setOpen(false);
  }

  return (
    <Dialog open={open} onOpenChange={(v) => !v && dismiss()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>Restore previous session?</DialogTitle>
        </DialogHeader>
        <div className="space-y-2 text-sm">
          <p className="text-muted-foreground">
            These scripts were running when procman last closed:
          </p>
          <ul className="ml-4 list-disc space-y-0.5">
            {items.map((it) => (
              <li key={it.scriptId} className="font-mono">
                {it.label}
              </li>
            ))}
          </ul>
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={dismiss}>
            Not now
          </Button>
          <Button onClick={restoreAll}>Start all ({items.length})</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
