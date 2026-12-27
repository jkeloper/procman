import { beforeEach, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen, within } from '@testing-library/react';

const { killProcess, listScripts } = vi.hoisted(() => ({
  killProcess: vi.fn().mockResolvedValue(undefined),
  listScripts: vi.fn(),
}));
vi.mock('@/api/tauri', async () => {
  const actual = await vi.importActual<typeof import('@/api/tauri')>('@/api/tauri');
  return {
    ...actual,
    api: {
      ...actual.api,
      listScripts,
      killProcess,
      tunnelStatus: vi.fn().mockResolvedValue([]),
      portStatusAll: vi.fn().mockResolvedValue([]),
    },
  };
});

import { ProcessGrid } from '../ProcessGrid';
import { ConfirmProvider } from '@/components/ConfirmDialog';
import { EMPTY_PROCESS_STATUS, RuntimeStatusContext } from '@/context/runtimeStatus';
import type { RuntimeStatus, Script } from '@/api/tauri';

function mkScript(id: string, over: Partial<Script> = {}): Script {
  return {
    id,
    name: id,
    command: `run ${id}`,
    ports: [],
    auto_restart: false,
    auto_restart_policy: null,
    env_file: null,
    schedule: null,
    depends_on: [],
    ...over,
  };
}

async function renderGrid(statuses: Record<string, RuntimeStatus>) {
  await act(async () => {
    render(
      <ConfirmProvider>
        <RuntimeStatusContext.Provider value={{ ...EMPTY_PROCESS_STATUS, statuses }}>
          <ProcessGrid projectId="p1" projectPath="/p1" onScriptsChanged={vi.fn()} />
        </RuntimeStatusContext.Provider>
      </ConfirmProvider>,
    );
  });
}

async function click(button: string, answer: string) {
  fireEvent.click(screen.getByRole('button', { name: button }));
  await act(async () => {
    fireEvent.click(within(screen.getByRole('dialog')).getByRole('button', { name: answer }));
  });
}

const stopped = () => killProcess.mock.calls.map(([id]) => id).sort();

beforeEach(() => {
  vi.clearAllMocks();
});

it.each([
  ['Stop', 'Stop', ['web']],
  ['Stop', 'Cancel', []],
  ['Stop all', 'Cancel', []],
])('"%s" and then "%s" stops %j', async (button, answer, expected) => {
  listScripts.mockResolvedValue([mkScript('web'), mkScript('idle')]);
  await renderGrid({ web: 'running', idle: 'stopped' });

  await click(button, answer);

  expect(stopped()).toEqual(expected);
});

// Between two automatic restarts a script counts as crashed.
it('"Stop all" also stops the scripts that would start again by themselves', async () => {
  const policy = { enabled: true, max_retries: 5, backoff_ms: 1000, jitter_ms: 500 };
  listScripts.mockResolvedValue([
    mkScript('web'),
    mkScript('switched-on', { auto_restart: true }),
    mkScript('by-policy', { auto_restart_policy: policy }),
    // A policy that is off wins over the switch. Its log is still of use.
    mkScript('gone', { auto_restart: true, auto_restart_policy: { ...policy, enabled: false } }),
    mkScript('idle', { auto_restart: true }),
  ]);
  await renderGrid({
    web: 'running', 'switched-on': 'crashed', 'by-policy': 'crashed', gone: 'crashed', idle: 'stopped',
  });

  await click('Stop all', 'Stop all');

  expect(stopped()).toEqual(['by-policy', 'switched-on', 'web']);
});
