/**
 * A preset: one YAML file that adds a set of agents to an install.
 *
 * Its agents become ordinary entries in `agents.list`. Nothing records where
 * they came from, so editing or deleting one works as it does for any other.
 *
 * A preset is written by a stranger, so the shape leaves out everything that
 * belongs to the install: the model, the provider, the network, the exec rules
 * and how a container is hardened. Unknown keys are refused rather than
 * dropped, so a file that asks for one of those says so instead of installing
 * without it.
 */

import { z } from 'zod';

import {
  AgentEntrySchema,
  ReasoningEffortSchema,
  SubagentRefSchema,
} from './config.js';
import { EnvironmentDefinitionSchema } from './environment.js';
import { ToolPermissionSchema } from './tools.js';

/** One agent, in the words `agents.list` uses for the same settings. */
export const PresetAgentSchema = z
  .object({
    /** Shown in the UI. Empty falls back to the id. */
    label: z.string().default(''),
    /** Replaces the built-in system prompt. May use its placeholders. */
    systemPrompt: z.string().min(1),
    /** Absent means the agent does not have the tool. */
    tools: z.record(z.string(), ToolPermissionSchema).default({}),
    /** Other agents in this preset that this one may ask. */
    subagents: z.array(SubagentRefSchema).default([]),
    temperature: z.number().min(0).max(2).optional(),
    reasoningEffort: ReasoningEffortSchema.optional(),
    maxToolIterations: z.number().int().positive().optional(),
  })
  .strict();
export type PresetAgent = z.infer<typeof PresetAgentSchema>;

/** What the container may spend. Unset takes the usual default. */
export const PresetLimitsSchema = z
  .object({
    memoryMb: z.number().int().positive().optional(),
    cpus: z.number().min(0.1).optional(),
  })
  .strict();
export type PresetLimits = z.infer<typeof PresetLimitsSchema>;

/**
 * The container the preset's agents run commands in.
 *
 * Installing writes an ordinary environment definition named after the preset,
 * with the default hardening and no network.
 */
export const PresetEnvironmentSchema = z
  .object({
    /** `name@sha256:<digest>`, in a registry the reader can pull from. */
    image: z.string().min(1),
    /** What the image holds. The agents are told this. */
    prompt: z.string().min(1),
    limits: PresetLimitsSchema.prefault({}),
  })
  .strict();
export type PresetEnvironment = z.infer<typeof PresetEnvironmentSchema>;

export const PresetSchema = z
  .object({
    schema: z.literal('darkwire.preset/1'),
    /** Names the preset. Not a prefix: agents install under their own ids. */
    id: z.string().min(1).max(40),
    version: z.string().default('0.0.0'),
    label: z.string().default(''),
    /** What it is for, in a sentence. Shown before installing. */
    description: z.string().default(''),
    /** Unset, the agents run where the default agent does. */
    environment: PresetEnvironmentSchema.optional(),
    agents: z.record(z.string(), PresetAgentSchema),
  })
  .strict();
export type Preset = z.infer<typeof PresetSchema>;

/** `POST /api/presets/preview`. The file itself, or where to fetch it. */
export const PresetPreviewRequestSchema = z.discriminatedUnion('from', [
  z.object({ from: z.literal('text'), text: z.string() }).strict(),
  z.object({ from: z.literal('url'), url: z.string() }).strict(),
]);
export type PresetPreviewRequest = z.infer<typeof PresetPreviewRequestSchema>;

/**
 * What installing it would write.
 *
 * Both halves are ready to send back, and that is the whole of installing: what
 * was reviewed is what is saved. `environment` goes first, to
 * `PUT /api/environments/:name`, because an agent may not name one that is not
 * there. `agents` is `agents.list` in `PATCH /api/settings`.
 */
export const PresetPreviewResponseSchema = z.object({
  preset: PresetSchema,
  agents: z.record(z.string(), AgentEntrySchema),
  /** Ids this install already uses. Installing replaces those agents. */
  conflicts: z.array(z.string()),
  /** The definition its container would be installed as. */
  environment: EnvironmentDefinitionSchema.optional(),
  /** Whether a different environment already has that name. */
  replacesEnvironment: z.boolean(),
});
export type PresetPreviewResponse = z.infer<typeof PresetPreviewResponseSchema>;
