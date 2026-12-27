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

beforeEach(() => {
  webIsUp = Promise.resolve();
  invoke.mockReset();
  invoke.mockImplementation(async (command: string, args?: { scriptId?: string }) => {
    const members = ['web', 'redis'].map((script_id) => ({ project_id: 'p1', script_id }));
    switch (command) {
      case 'last_running_ordered':
        return ['web', 'redis'];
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

// A script waits up to 30 s for those it depends on. Closing the dialog empties the list of what
// to offer at the next launch, so it must not stay open while scripts are already starting.
it('the last session is started without waiting for its slowest script', async () => {
  webIsUp = new Promise(() => {});
  render(
    <ToastProvider>
      <RestorePrompt projects={projects} />
    </ToastProvider>,
  );
  const start = await screen.findByText('Start all (2)');
  await act(async () => void fireEvent.click(start));

  expect(screen.getByText(`shop/redis: ${reason}`)).toBeInTheDocument();
  expect(screen.queryByRole('dialog')).toBeNull();
  const emptied = invoke.mock.calls.filter(([command]) => command === 'clear_last_running');
  expect(emptied).toHaveLength(1);
});
