import { describe, expect, it } from 'vitest';

import { PresetPreviewRequestSchema, PresetSchema } from '#src/index.js';

const MINIMAL = {
  schema: 'darkwire.preset/1',
  id: 'demo',
  agents: { helper: { systemPrompt: 'Help.' } },
};

describe('PresetSchema', () => {
  it('needs a schema, an id and a prompt for each agent', () => {
    const preset = PresetSchema.parse(MINIMAL);

    expect(preset.version).toBe('0.0.0');
    expect(preset.agents.helper).toEqual({
      label: '',
      systemPrompt: 'Help.',
      tools: {},
      subagents: [],
    });
    expect(() =>
      PresetSchema.parse({ ...MINIMAL, agents: { helper: {} } }),
    ).toThrow();
  });

  it('takes a container as an image, a description and a budget', () => {
    const environment = { image: 'a@sha256:b', prompt: 'Alpine.' };

    expect(PresetSchema.parse({ ...MINIMAL, environment }).environment).toEqual(
      { ...environment, limits: {} },
    );
    for (const extra of [{ network: 'open' }, { limits: { memoryMb: 0 } }]) {
      expect(
        PresetSchema.safeParse({
          ...MINIMAL,
          environment: { ...environment, ...extra },
        }).success,
      ).toBe(false);
    }
  });

  it('refuses a setting that belongs to the install', () => {
    const helper = { systemPrompt: 'Help.', model: 'qwen3' };

    expect(() =>
      PresetSchema.parse({ ...MINIMAL, agents: { helper } }),
    ).toThrow(/model/u);
  });
});

describe('PresetPreviewRequestSchema', () => {
  it('takes the text or an address, and not both', () => {
    expect(
      PresetPreviewRequestSchema.safeParse({ from: 'text', text: 'a' }).success,
    ).toBe(true);
    expect(
      PresetPreviewRequestSchema.safeParse({
        from: 'url',
        url: 'https://example.com/a.yaml',
        text: 'a',
      }).success,
    ).toBe(false);
  });
});
