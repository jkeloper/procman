// WS7-3: ScriptEditor progressive disclosure (Basic / Advanced).
//
// Covers:
//   1. Basic fields (name, command, declared ports) are always visible.
//   2. Advanced fields (env file, dependencies, restart policy, schedule)
//      are collapsed by default for a new script and reveal on toggle.
//   3. Editing an existing script with an advanced field configured
//      auto-expands the Advanced section so the value stays visible.
//   4. inferPortFromCommand still extracts ports from command strings
//      (declare-time autofill helper, not a runtime path).

import { describe, expect, it, vi, beforeEach } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';

// ScriptEditor loads sibling scripts via api.listScripts on open and saves
// via create/update. Stub the whole api so no real Tauri calls happen.
vi.mock('@/api/tauri', async () => {
  const actual = await vi.importActual<typeof import('@/api/tauri')>(
    '@/api/tauri',
  );
  return {
    ...actual,
    api: {
      ...actual.api,
      listScripts: vi.fn().mockResolvedValue([]),
      createScript: vi.fn().mockResolvedValue({ id: 'new' }),
      updateScript: vi.fn().mockResolvedValue(undefined),
    },
  };
});

import { ScriptEditor, inferPortFromCommand } from '../ScriptEditor';
import { ConfirmProvider } from '@/components/ConfirmDialog';
import { api, type Script } from '@/api/tauri';

function mkScript(overrides: Partial<Script>): Script {
  return {
    id: 's1',
    name: 'dev',
    command: 'pnpm dev',
    ports: [],
    auto_restart: false,
    auto_restart_policy: null,
    env_file: null,
    schedule: null,
    depends_on: [],
    ...overrides,
  };
}

async function renderEditor(existing: Script | null, onOpenChange = () => {}, onSaved = () => {}) {
  await act(async () => {
    render(
      <ConfirmProvider>
        <ScriptEditor
          open
          onOpenChange={onOpenChange}
          projectId="p1"
          existing={existing}
          onSaved={onSaved}
        />
      </ConfirmProvider>,
    );
  });
}

describe('ScriptEditor progressive disclosure', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it('shows Basic fields and collapses Advanced for a new script', async () => {
    await renderEditor(null);

    // Basic, always visible.
    expect(screen.getByPlaceholderText('Script name')).toBeInTheDocument();
    expect(
      screen.getByPlaceholderText(/pnpm dev/),
    ).toBeInTheDocument();
    expect(screen.getByText('Declared ports')).toBeInTheDocument();

    // Advanced toggle is present and collapsed.
    const toggle = screen.getByRole('button', { name: /Advanced/ });
    expect(toggle).toHaveAttribute('aria-expanded', 'false');

    // Advanced fields hidden while collapsed.
    expect(screen.queryByText('.env file')).not.toBeInTheDocument();
    expect(screen.queryByText('Schedule')).not.toBeInTheDocument();
  });

  it('reveals Advanced fields on toggle', async () => {
    await renderEditor(null);
    const toggle = screen.getByRole('button', { name: /Advanced/ });

    await act(async () => {
      fireEvent.click(toggle);
    });

    expect(toggle).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByText('.env file')).toBeInTheDocument();
    expect(screen.getByText('Schedule')).toBeInTheDocument();
    expect(
      screen.getByText('Advanced auto-restart policy'),
    ).toBeInTheDocument();
  });

  it('auto-expands Advanced when editing a script with an env file', async () => {
    await renderEditor(mkScript({ env_file: '.env.local' }));

    const toggle = screen.getByRole('button', { name: /Advanced/ });
    expect(toggle).toHaveAttribute('aria-expanded', 'true');
    expect(screen.getByDisplayValue('.env.local')).toBeInTheDocument();
  });

  it('keeps Advanced collapsed when editing a script with no advanced fields', async () => {
    await renderEditor(mkScript({}));

    const toggle = screen.getByRole('button', { name: /Advanced/ });
    expect(toggle).toHaveAttribute('aria-expanded', 'false');
  });
});

describe('ScriptEditor saving', () => {
  const policy = { enabled: true, max_retries: 5, backoff_ms: 1000, jitter_ms: 500 };

  beforeEach(() => {
    vi.clearAllMocks();
  });

  async function save(button = 'Save changes') {
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: button }));
    });
  }

  it('sends what was switched off or emptied', async () => {
    await renderEditor(
      mkScript({
        env_file: '.env.local',
        schedule: { enabled: true, cron: '0 2 * * *' },
        auto_restart_policy: policy,
      }),
    );

    fireEvent.change(screen.getByDisplayValue('.env.local'), { target: { value: '' } });
    fireEvent.click(screen.getByLabelText('Schedule'));
    fireEvent.click(screen.getByLabelText(/Advanced auto-restart policy/));
    await save();

    expect(api.updateScript).toHaveBeenCalledWith('p1', 's1', {
      envFile: null,
      // Its time stays for when it is switched on again.
      schedule: { enabled: false, cron: '0 2 * * *' },
      autoRestartPolicy: null,
    });
  });

  it('sends every other field that was changed', async () => {
    const port = { name: 'web', number: 3000, bind: '127.0.0.1', optional: false, note: null };
    vi.mocked(api.listScripts).mockResolvedValueOnce([mkScript({ id: 'db', name: 'db' })]);
    await renderEditor(mkScript({ ports: [port], auto_restart: true }));

    fireEvent.change(screen.getByDisplayValue('pnpm dev'), { target: { value: 'pnpm start' } });
    fireEvent.change(screen.getAllByDisplayValue('3000')[1], { target: { value: '4000' } });
    fireEvent.click(screen.getByLabelText('auto-restart'));
    fireEvent.click(screen.getByRole('button', { name: /Advanced/ }));
    fireEvent.click(screen.getByRole('button', { name: 'db' }));
    await save();

    expect(api.updateScript).toHaveBeenCalledWith('p1', 's1', {
      command: 'pnpm start',
      ports: [{ ...port, number: 4000 }],
      autoRestart: false,
      dependsOn: ['db'],
    });
  });

  it('closes when it has saved, and says why when it could not', async () => {
    const [onOpenChange, onSaved] = [vi.fn(), vi.fn()];
    vi.mocked(api.updateScript).mockRejectedValueOnce('disk is full');
    await renderEditor(mkScript({}), onOpenChange, onSaved);
    fireEvent.change(screen.getByDisplayValue('dev'), { target: { value: 'web' } });

    await save();
    expect(screen.getByText('disk is full')).toBeInTheDocument();
    expect(onOpenChange).not.toHaveBeenCalled();
    expect(onSaved).not.toHaveBeenCalled();

    await save();
    expect(onOpenChange).toHaveBeenCalledWith(false);
    expect(onSaved).toHaveBeenCalled();
  });

  // config.yaml may have been edited elsewhere while the list on screen stayed the same.
  it.each([true, false])('does not send what was not touched here', async (scheduled) => {
    await renderEditor(
      mkScript({
        ports: [{ name: 'web', number: 3000, bind: '127.0.0.1', optional: false, note: null }],
        depends_on: ['db'],
        env_file: '.env.local',
        schedule: { cron: '0 2 * * *', enabled: scheduled },
        auto_restart_policy: policy,
      }),
    );

    fireEvent.change(screen.getByDisplayValue('dev'), { target: { value: 'web' } });
    await save();

    expect(api.updateScript).toHaveBeenCalledWith('p1', 's1', { name: 'web' });
  });

  // With a second call for the policy, a refused number left a half finished script behind.
  it('creates a script with a restart policy in one go', async () => {
    await renderEditor(null);
    fireEvent.change(screen.getByPlaceholderText('Script name'), { target: { value: 'dev' } });
    fireEvent.change(screen.getByPlaceholderText(/pnpm dev/), { target: { value: 'pnpm dev' } });
    fireEvent.click(screen.getByRole('button', { name: /Advanced/ }));
    fireEvent.click(screen.getByLabelText(/Advanced auto-restart policy/));

    await save('Create script');

    expect(api.createScript).toHaveBeenCalledWith(
      'p1', 'dev', 'pnpm dev', false, null, [], [], null, policy,
    );
    expect(api.updateScript).not.toHaveBeenCalled();
  });
});

describe('inferPortFromCommand', () => {
  it('extracts ports from common flag shapes', () => {
    expect(inferPortFromCommand('pnpm dev --port 4242')).toBe(4242);
    expect(inferPortFromCommand('vite --port=5173')).toBe(5173);
    expect(inferPortFromCommand('node server -p 8080')).toBe(8080);
    expect(inferPortFromCommand('PORT=3000 npm start')).toBe(3000);
    expect(inferPortFromCommand('java -Dserver.port=9090')).toBe(9090);
  });

  it('returns null when no port is present', () => {
    expect(inferPortFromCommand('pnpm build')).toBeNull();
    expect(inferPortFromCommand('cargo test')).toBeNull();
  });
});
