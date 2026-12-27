// Several scripts can be started at once: those of the last session, or a group from its panel
// or from the palette. One that is refused must not be missing without a word.

import { beforeEach, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));

import { ConfirmProvider } from '@/components/ConfirmDialog';
import { ToastProvider } from '@/components/Toast';
import { GroupsPanel } from '@/components/group/GroupsPanel';
import { CommandPalette } from '@/components/palette/CommandPalette';
import { RestorePrompt } from '@/components/session/RestorePrompt';
import type { Project, Script } from '@/api/tauri';

const script = (id: string): Script => ({
  id,
  name: id,
  command: `run ${id}`,
  ports: [],
  auto_restart: false,
  auto_restart_policy: null,
  env_file: null,
  schedule: null,
  depends_on: [],
});
const projects: Project[] = [
  { id: 'p1', name: 'shop', path: '/shop', scripts: [script('web'), script('redis')] },
];
const reason = 'port :6379 is already used by pid 4711 (redis-server)';
let webIsUp: Promise<void>;
let listIsEmpty: Promise<void>;
const sent = () => invoke.mock.calls.map(([command, args]) => [command, args?.scriptId]);

beforeEach(() => {
  webIsUp = Promise.resolve();
  listIsEmpty = Promise.resolve();
  invoke.mockReset();
  invoke.mockImplementation(async (command: string, args?: { scriptId?: string }) => {
    const members = ['web', 'redis'].map((script_id) => ({ project_id: 'p1', script_id }));
    switch (command) {
      case 'last_running_ordered':
        return ['web', 'redis'];
      case 'clear_last_running':
        await listIsEmpty;
        return null;
      case 'spawn_process':
        if (args?.scriptId === 'redis') throw reason;
        await webIsUp;
        return 4242;
      case 'list_groups':
        return [{ id: 'g1', name: 'Morning', members }];
      case 'run_group':
        return members.map((member) =>
          member.script_id === 'redis'
            ? { ...member, ok: false, error: reason, pid: null }
            : { ...member, ok: true, error: null, pid: 4242 },
        );
      default:
        return null;
    }
  });
});

it.each([
  ['the last session', 'Start all (2)', <RestorePrompt projects={projects} />],
  ['a group in its panel', 'Run', <GroupsPanel projects={projects} />],
  [
    'a group in the palette',
    'Morning',
    <CommandPalette projects={projects} statuses={{}} onSelectProject={vi.fn()} />,
  ],
])('starting %s says which script did not start, and why', async (_, button, ui) => {
  render(
    <ToastProvider>
      <ConfirmProvider>{ui}</ConfirmProvider>
    </ToastProvider>,
  );
  fireEvent.keyDown(window, { key: 'k', metaKey: true }); // opens the palette
  const start = await screen.findByText(button);
  await act(async () => void fireEvent.click(start));

  expect(screen.getByText(`shop/redis: ${reason}`)).toBeInTheDocument();
  expect(screen.queryByText(/shop\/web:/)).toBeNull();
});

// Emptying the list of what to offer at the next launch takes out whatever has started before.
// A start can take 30 s, because a script waits for those it depends on.
it('the last session starts once, with an empty list, and each refusal is shown at once', async () => {
  let emptied = () => {};
  listIsEmpty = new Promise((done) => (emptied = done));
  webIsUp = new Promise(() => {});
  render(
    <ToastProvider>
      <RestorePrompt projects={projects} />
    </ToastProvider>,
  );
  const start = await screen.findByText('Start all (2)');
  invoke.mockClear();

  // The buttons are still there while the dialog closes.
  await act(async () => {
    fireEvent.click(start);
    fireEvent.click(start);
    fireEvent.click(screen.getByText('Not now'));
  });
  expect(screen.queryByRole('dialog')).toBeNull();
  expect(sent()).toEqual([['clear_last_running', undefined]]);

  await act(async () => emptied());
  expect(sent().slice(1)).toEqual([
    ['spawn_process', 'web'],
    ['spawn_process', 'redis'],
  ]);
  expect(screen.getByText(`shop/redis: ${reason}`)).toBeInTheDocument();
});

it('the last session starts even if its list cannot be emptied', async () => {
  let fails = () => {};
  listIsEmpty = new Promise((_, reject) => (fails = () => reject('disk is full')));
  render(
    <ToastProvider>
      <RestorePrompt projects={projects} />
    </ToastProvider>,
  );
  fireEvent.click(await screen.findByText('Start all (2)'));

  await act(async () => fails());

  expect(sent()).toContainEqual(['spawn_process', 'web']);
});

it.each([
  ['"Not now"', () => fireEvent.click(screen.getByText('Not now'))],
  ['Escape', () => fireEvent.keyDown(screen.getByRole('dialog'), { key: 'Escape' })],
])('%s starts nothing, even if "Start all" is clicked while the dialog closes', async (_, decline) => {
  render(
    <ToastProvider>
      <RestorePrompt projects={projects} />
    </ToastProvider>,
  );
  const start = await screen.findByText('Start all (2)');
  invoke.mockClear();

  await act(async () => {
    decline();
    fireEvent.click(start);
  });

  expect(screen.queryByRole('dialog')).toBeNull();
  expect(sent()).toEqual([['clear_last_running', undefined]]);
});
