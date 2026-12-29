/** Reviewing a preset, then installing exactly what was reviewed. */

import { RouterProvider, createMemoryHistory } from '@tanstack/react-router';
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it } from 'vitest';

import {
  ConfigSchema,
  EnvironmentDefinitionSchema,
  PresetPreviewResponseSchema,
  type PresetPreviewResponse,
} from '@darkwire/protocol';

import { Providers } from '@/app/providers.js';
import { createAppRouter } from '@/app/router.js';
import {
  stubApi,
  testQueryClient,
  type RecordedRequest,
  type StubRoute,
} from '@testkit/render.js';
import { STATUS } from '@testkit/fixtures.js';

const SETTINGS = {
  config: ConfigSchema.parse({}),
  credentialsPresent: {},
};

const HELPER = { systemPrompt: 'Look things up.', tools: {} };

const LEAD = {
  label: 'Lead',
  systemPrompt: 'Lead the work.',
  tools: { read: 'allow', grep: 'allow', exec: 'ask' },
  subagents: [{ id: 'helper', prompt: 'Ask it for facts.' }],
};

const CONTAINER = EnvironmentDefinitionSchema.parse({
  schema: 'darkwire.environment/1',
  name: 'demo',
  image: 'ghcr.io/someone/tools@sha256:abc',
  prompt: 'Alpine, with git.',
  limits: { memoryMb: 900 },
});

function plan(
  conflicts: readonly string[] = [],
  container: Partial<PresetPreviewResponse> = {},
): PresetPreviewResponse {
  return PresetPreviewResponseSchema.parse({
    replacesEnvironment: false,
    ...container,
    preset: {
      schema: 'darkwire.preset/1',
      id: 'demo',
      version: '1.2.0',
      label: 'Demo team',
      description: 'Shows how.',
      agents: { lead: LEAD, helper: HELPER },
    },
    agents: { lead: { ...LEAD, model: 'qwen3' }, helper: { ...HELPER } },
    conflicts,
  });
}

function mount(
  preview: StubRoute,
  saveEnvironment: StubRoute = [200, { environments: [] }],
): {
  readonly user: ReturnType<typeof userEvent.setup>;
  readonly calls: RecordedRequest[];
  readonly router: ReturnType<typeof createAppRouter>;
} {
  const calls = stubApi({
    '/api/auth/me': [200, { username: 'ghost' }],
    '/api/setup': [200, { needed: false, hasPassword: true }],
    '/api/workspaces': [200, { workspaces: [] }],
    '/api/status': [200, STATUS],
    '/api/sessions': [200, { sessions: [], total: 0 }],
    '/api/notifications': [
      200,
      { notifications: [], unreadCount: 0, total: 0 },
    ],
    '/api/settings': [200, SETTINGS],
    'PATCH /api/settings': [200, SETTINGS],
    '/api/agents': [200, { agents: [] }],
    'POST /api/presets/preview': preview,
    'PUT /api/environments/demo': saveEnvironment,
  });
  const router = createAppRouter();
  router.update({
    history: createMemoryHistory({ initialEntries: ['/agents'] }),
  });
  render(
    <Providers client={testQueryClient()}>
      <RouterProvider router={router} />
    </Providers>,
  );
  return { user: userEvent.setup(), calls, router };
}

async function openPage(
  user: ReturnType<typeof userEvent.setup>,
): Promise<void> {
  await user.click(
    await screen.findByRole('link', { name: 'Install a preset' }),
  );
  await screen.findByRole('heading', { name: 'Install a preset' });
}

const bodiesOf = (
  calls: readonly RecordedRequest[],
  method: string,
): unknown[] =>
  calls.filter((call) => call.method === method).map((call) => call.body);

describe('installing a preset', () => {
  it('shows every prompt and permission before anything is saved', async () => {
    const { user, calls } = mount([200, plan()]);
    await openPage(user);

    await user.type(
      screen.getByLabelText('Address'),
      'https://example.com/a.yaml',
    );
    await user.click(screen.getByRole('button', { name: 'Review' }));

    expect(
      await screen.findByRole('heading', { name: 'Demo team' }),
    ).toBeInTheDocument();
    for (const text of [
      'Shows how.',
      'read, grep',
      'exec',
      'Lead the work.',
      'helper: Ask it for facts.',
      'Look things up.',
    ]) {
      expect(screen.getByText(text)).toBeInTheDocument();
    }
    expect(bodiesOf(calls, 'POST')).toContainEqual({
      from: 'url',
      url: 'https://example.com/a.yaml',
    });
    expect(bodiesOf(calls, 'PATCH')).toHaveLength(0);
  });

  it('saves the agents that were reviewed, then lists them', async () => {
    const { user, calls, router } = mount([200, plan()]);
    await openPage(user);

    await user.upload(
      screen.getByLabelText('Preset file'),
      new File(['the file'], 'demo.yaml'),
    );
    await user.click(await screen.findByRole('button', { name: 'Install' }));

    await waitFor(() => {
      expect(router.state.location.pathname).toBe('/agents');
    });
    expect(bodiesOf(calls, 'POST')).toContainEqual({
      from: 'text',
      text: 'the file',
    });
    expect(bodiesOf(calls, 'PATCH')).toEqual([
      { agents: { list: plan().agents } },
    ]);
  });

  it('names the agents it would replace', async () => {
    const { user } = mount([200, plan(['lead'])]);
    await openPage(user);

    await user.upload(
      screen.getByLabelText('Preset file'),
      new File(['the file'], 'demo.yaml'),
    );

    expect(
      await screen.findByText(/Installing replaces: lead\./u),
    ).toBeInTheDocument();
    expect(
      screen.getByRole('button', { name: 'Replace and install' }),
    ).toBeInTheDocument();
  });

  it('shows a container, then installs it before its agents', async () => {
    const { user, calls, router } = mount([
      200,
      plan([], { environment: CONTAINER }),
    ]);
    await openPage(user);

    await user.upload(
      screen.getByLabelText('Preset file'),
      new File(['the file'], 'demo.yaml'),
    );
    const install = await screen.findByRole('button', { name: 'Install' });
    for (const text of [
      CONTAINER.image,
      '900 MB of memory, 1 CPU',
      'None, until you allow it on an agent',
      'Alpine, with git.',
    ]) {
      expect(screen.getByText(text)).toBeInTheDocument();
    }
    await user.click(install);

    await waitFor(() => {
      expect(router.state.location.pathname).toBe('/agents');
    });
    const writes = calls.filter((call) => /PUT|PATCH/u.test(call.method));
    expect(writes.map((call) => call.body)).toEqual([
      CONTAINER,
      { agents: { list: plan().agents } },
    ]);
  });

  it('adds no agents when the container could not be saved', async () => {
    const message = 'Environment "demo" could not be written';
    const { user, calls } = mount(
      [200, plan([], { environment: CONTAINER, replacesEnvironment: true })],
      [500, { error: { code: 'internal', message, requestId: 'r' } }],
    );
    await openPage(user);

    await user.upload(
      screen.getByLabelText('Preset file'),
      new File(['the file'], 'demo.yaml'),
    );
    expect(
      await screen.findByText(/Installing replaces: the environment “demo”\./u),
    ).toBeInTheDocument();
    await user.click(
      screen.getByRole('button', { name: 'Replace and install' }),
    );

    expect(await screen.findByText(message)).toBeInTheDocument();
    expect(bodiesOf(calls, 'PATCH')).toHaveLength(0);
  });

  it('says why a preset was refused, and offers no install', async () => {
    const message = 'Preset cannot be installed: agents.lead.tools.exec';
    const { user } = mount([
      422,
      { error: { code: 'bad_request', message, requestId: 'r' } },
    ]);
    await openPage(user);

    await user.upload(
      screen.getByLabelText('Preset file'),
      new File(['the file'], 'demo.yaml'),
    );

    expect(await screen.findByRole('alert')).toHaveTextContent(message);
    expect(
      screen.queryByRole('button', { name: 'Install' }),
    ).not.toBeInTheDocument();
  });
});
