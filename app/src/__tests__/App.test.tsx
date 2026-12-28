import { beforeEach, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';

const { getSettings, updateSettings, listeners } = vi.hoisted(() => ({
  getSettings: vi.fn(),
  updateSettings: vi.fn(),
  listeners: [] as { event: string; run: () => void }[],
}));
vi.mock('@tauri-apps/api/event', () => ({
  listen: (event: string, run: () => void) => {
    listeners.push({ event, run });
    return Promise.resolve(() => {});
  },
}));
vi.mock('@/api/tauri', async () => {
  const actual = await vi.importActual<typeof import('@/api/tauri')>('@/api/tauri');
  return { ...actual, api: { ...actual.api, getSettings, updateSettings } };
});
vi.mock('@/layouts/MainLayout', () => ({ MainLayout: () => null }));
vi.mock('@/context/RuntimeProvider', () => ({
  RuntimeProvider: ({ children }: { children: React.ReactNode }) => children,
}));
vi.mock('@/components/settings/SettingsDialog', () => ({
  SettingsDialog: ({ onShowOnboarding }: { onShowOnboarding: () => void }) => (
    <button onClick={onShowOnboarding}>Show onboarding again</button>
  ),
}));

import App from '../App';

const onboarded = (onboarded: boolean) => getSettings.mockResolvedValue({ onboarded });
const firstRunScreen = () => screen.queryByText('Welcome to procman');

beforeEach(() => {
  vi.clearAllMocks();
  listeners.length = 0;
  updateSettings.mockImplementation(async (patch) => patch);
});

it('the first-run screen does not flash up at every launch', async () => {
  getSettings.mockReturnValue(new Promise(() => {})); // still being read
  await act(async () => void render(<App />));

  expect(firstRunScreen()).toBeNull();
});

// The projects are listed again then, and the screen would hide them.
it('the first-run screen goes away once a config file that was missing has been read', async () => {
  onboarded(false);
  await act(async () => void render(<App />));
  expect(firstRunScreen()).toBeInTheDocument();

  onboarded(true);
  await act(async () => {
    for (const { event, run } of listeners) if (event === 'config-changed') run();
  });

  expect(firstRunScreen()).toBeNull();
  expect(updateSettings).not.toHaveBeenCalled();
});

it('the first-run screen can be skipped, and shown again from the settings', async () => {
  onboarded(false);
  await act(async () => void render(<App />));
  const skip = () => act(async () => void fireEvent.click(screen.getByText('Skip')));

  await skip();
  expect(firstRunScreen()).toBeNull();
  expect(updateSettings).toHaveBeenCalledWith({ onboarded: true });

  fireEvent.click(screen.getByText('Show onboarding again'));
  expect(firstRunScreen()).toBeInTheDocument();
  await skip();
  expect(firstRunScreen()).toBeNull();
});
