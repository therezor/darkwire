/**
 * Installing the repository's example presets, against the real stack.
 *
 * The parser, the route and the page each have their own tests. What only this
 * shows is that a real file becomes real agents.
 */

import { fileURLToPath } from 'node:url';

import { expect, test } from '../src/fixtures.js';

const example = (name: string): string =>
  fileURLToPath(
    new URL(`../../../examples/presets/${name}.yaml`, import.meta.url),
  );

test('a preset file becomes agents a turn can run on', async ({
  app,
  harness,
}) => {
  await app.goto(`${harness.url}/agents`);
  await app.getByRole('link', { name: 'Install a preset' }).click();
  await app.getByLabel('Preset file').setInputFiles(example('code-review'));

  await expect(
    app.getByRole('heading', { name: 'Code review', exact: true }),
  ).toBeVisible();
  await app.getByRole('button', { name: 'Install', exact: true }).click();

  await expect(
    app.getByRole('link', { name: 'Edit Code reviewer' }),
  ).toBeVisible();
  const response = await app.request.get(`${harness.url}/api/agents`);
  const { agents } = (await response.json()) as {
    agents: ReadonlyArray<{ id: string; model: string }>;
  };
  const byId = new Map(agents.map((agent) => [agent.id, agent.model]));
  expect(byId.get('reviewer')).toBe(byId.get('default'));
  expect(byId.has('test-runner')).toBe(true);
});

test('a preset brings the container its agents run in', async ({
  app,
  harness,
}) => {
  await app.goto(`${harness.url}/agents/new/preset`);
  await app.getByLabel('Preset file').setInputFiles(example('shell-check'));
  await app.getByRole('button', { name: 'Install', exact: true }).click();

  await expect(
    app.getByRole('link', { name: 'Edit Shell checker' }),
  ).toBeVisible();
  const read = async (path: string): Promise<unknown> =>
    await (await app.request.get(`${harness.url}${path}`)).json();
  expect(await read('/api/environments')).toMatchObject({
    environments: [{ name: 'shell-check', weakened: [] }],
  });
  expect(await read('/api/settings')).toMatchObject({
    config: {
      agents: {
        list: { 'shell-checker': { environment: { name: 'shell-check' } } },
      },
    },
  });
});
