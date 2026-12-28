// Tests the `api` wrapper in src/api/tauri.ts.
//
// We mock `@tauri-apps/api/core` so invoke() returns a caller-controlled
// payload. The wrapper MUST validate the response shape against its zod
// schema and throw a descriptive "IPC schema drift" error on mismatch.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

const invokeMock = vi.fn();

vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

// Import AFTER the mock is registered.
import { api } from '../tauri';

describe('api wrapper (mocked invoke)', () => {
  beforeEach(() => {
    invokeMock.mockReset();
  });

  afterEach(() => {
    invokeMock.mockReset();
  });

  it('listProjects forwards the correct command and validates response', async () => {
    invokeMock.mockResolvedValueOnce([
      { id: 'p1', name: 'web', path: '/tmp/web', scripts: [] },
    ]);
    const out = await api.listProjects();
    expect(invokeMock).toHaveBeenCalledWith('list_projects', {});
    expect(out).toHaveLength(1);
    expect(out[0].id).toBe('p1');
  });

  it('throws an IPC schema drift error on invalid response', async () => {
    invokeMock.mockResolvedValueOnce([
      // Missing required `path` — zod should reject.
      { id: 'p1', name: 'web', scripts: [] },
    ]);
    await expect(api.listProjects()).rejects.toThrow(/IPC schema drift/);
  });

  it('createScript wires camelCase args + applies script defaults', async () => {
    invokeMock.mockResolvedValueOnce({
      id: 's1',
      name: 'dev',
      command: 'pnpm dev',
    });
    const out = await api.createScript('p1', 'dev', 'pnpm dev', false);
    expect(invokeMock).toHaveBeenCalledWith(
      'create_script',
      expect.objectContaining({
        projectId: 'p1',
        name: 'dev',
        command: 'pnpm dev',
        autoRestart: false,
        envFile: null,
        ports: [],
        dependsOn: [],
        schedule: null,
      }),
    );
    // Default population from schema.
    expect(out.depends_on).toEqual([]);
    expect(out.ports).toEqual([]);
  });

  it('createScript sends everything that was entered', async () => {
    invokeMock.mockResolvedValueOnce({ id: 's1', name: 'dev', command: 'pnpm dev' });
    const port = { name: 'web', number: 3000, bind: '127.0.0.1', optional: false, note: null };
    const schedule = { enabled: true, cron: '0 9 * * *' };
    const policy = { enabled: true, max_retries: 3, backoff_ms: 1000, jitter_ms: 0 };
    await api.createScript('p1', 'dev', 'pnpm dev', true, '.env', [port], ['db'], schedule, policy);
    expect(invokeMock).toHaveBeenCalledWith('create_script', {
      projectId: 'p1',
      name: 'dev',
      command: 'pnpm dev',
      autoRestart: true,
      envFile: '.env',
      ports: [port],
      dependsOn: ['db'],
      schedule,
      autoRestartPolicy: policy,
    });
  });

  it('updateScript sends null for what was cleared and nothing for what was not touched', async () => {
    invokeMock.mockResolvedValueOnce({ id: 's1', name: 'dev', command: 'pnpm dev' });
    await api.updateScript('p1', 's1', { envFile: null, schedule: null });
    expect(invokeMock).toHaveBeenCalledWith('update_script', {
      projectId: 'p1',
      id: 's1',
      patch: { envFile: null, schedule: null },
    });
  });

  it('spawnProcess returns the raw number without schema validation', async () => {
    invokeMock.mockResolvedValueOnce(42);
    const pid = await api.spawnProcess('p1', 's1');
    expect(pid).toBe(42);
    expect(invokeMock).toHaveBeenCalledWith('spawn_process', {
      projectId: 'p1',
      scriptId: 's1',
      ignorePortConflicts: false,
    });
  });

  it('spawnProcess can explicitly bypass port conflicts', async () => {
    invokeMock.mockResolvedValueOnce(43);
    const pid = await api.spawnProcess('p1', 's1', true);
    expect(pid).toBe(43);
    expect(invokeMock).toHaveBeenCalledWith('spawn_process', {
      projectId: 'p1',
      scriptId: 's1',
      ignorePortConflicts: true,
    });
  });

  it('startPtySession wires dimensions and validates metadata', async () => {
    invokeMock.mockResolvedValueOnce({
      id: 'pty1',
      project_id: 'p1',
      script_id: 's1',
      pid: 1234,
      command: 'python -i',
      started_at_ms: 1_700_000_000_000,
    });
    const out = await api.startPtySession('p1', 's1', 120, 32);
    expect(invokeMock).toHaveBeenCalledWith('start_pty_session', {
      projectId: 'p1',
      scriptId: 's1',
      cols: 120,
      rows: 32,
    });
    expect(out.id).toBe('pty1');
  });

  it('runtimePorts validates the lightweight ports snapshot', async () => {
    invokeMock.mockResolvedValueOnce({
      generated_at_ms: 1_700_000_000_000,
      ports: [
        {
          port: 3000,
          pid: 1234,
          process_name: 'node',
          command: 'node server.js',
          managed: true,
          owner_project_id: 'p1',
          owner_script_id: 's1',
        },
      ],
    });
    const out = await api.runtimePorts();
    expect(invokeMock).toHaveBeenCalledWith('runtime_ports', {});
    expect(out.ports[0].managed).toBe(true);
  });
});
