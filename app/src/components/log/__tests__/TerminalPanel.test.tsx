// The buttons of the terminal view, and what closing it does. xterm needs a real browser.

import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('@tauri-apps/api/event', () => ({ listen: async () => () => {} }));
vi.mock('@xterm/addon-fit', () => ({ FitAddon: class { fit() {} } }));
vi.mock('@xterm/xterm', () => ({
  Terminal: class {
    cols = 80;
    rows = 24;
    loadAddon() {}
    open() {}
    reset() {}
    dispose() {}
    onData = () => ({ dispose() {} });
    onResize = () => ({ dispose() {} });
  },
}));

import { TerminalPanel } from '../TerminalPanel';

let sessions: number;
const asked = () =>
  invoke.mock.calls
    .filter(([command]) => command === 'start_pty_session' || command === 'kill_pty')
    .map(([command, { id, forGood }]) => [command, id, forGood]);

beforeEach(() => {
  sessions = 0;
  invoke.mockReset();
  invoke.mockImplementation(async (command: string) => {
    if (command !== 'start_pty_session') return null;
    sessions += 1;
    return {
      id: `session ${sessions}`,
      project_id: 'p1',
      script_id: 'web',
      pid: 4242,
      command: 'run web',
      started_at_ms: 0,
    };
  });
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      disconnect() {}
    },
  );
});
afterEach(() => vi.unstubAllGlobals());

const show = () => act(async () => render(<TerminalPanel projectId="p1" scriptId="web" />));
const click = (button: string) =>
  act(async () => void fireEvent.click(screen.getByRole('button', { name: button })));

it('Stop stops the script for good, and Restart only to start it again', async () => {
  await show();
  expect(asked()).toEqual([['start_pty_session', undefined, undefined]]);

  await click('Restart terminal');
  expect(asked().slice(1)).toEqual([
    ['kill_pty', 'session 1', false],
    ['start_pty_session', undefined, undefined],
  ]);

  await click('Stop terminal');
  expect(asked().slice(3)).toEqual([['kill_pty', 'session 2', true]]);
});

it('closing the view leaves the script running', async () => {
  const view = await show();

  await act(async () => view.unmount());

  expect(asked()).toEqual([['start_pty_session', undefined, undefined]]);
});
