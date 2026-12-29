/**
 * Adding the agents in a preset.
 *
 * The server reads the file and answers with what it would add. Install saves
 * exactly that, through the routes the editors use, so what was on screen is
 * what is stored. Each prompt is shown whole: in somebody else's preset, that is
 * the part that decides what the agent does.
 */

import { useMutation } from '@tanstack/react-query';
import { Link, useNavigate } from '@tanstack/react-router';
import { ArrowLeft, FileUp, TriangleAlert } from 'lucide-react';
import { useRef, useState, type JSX, type SubmitEvent } from 'react';
import { useTranslation } from 'react-i18next';

import type {
  AgentEntry,
  EnvironmentDefinition,
  PresetPreviewRequest,
  PresetPreviewResponse,
  ToolPermission,
} from '@darkwire/protocol';

import { PageTitle } from '@/app/page-title.js';
import { Section, TextField } from '@/components/form/controls.js';
import { Button } from '@/components/ui/button.js';
import { NoticeBlock } from '@/components/ui/notice.js';
import { api } from '@/lib/api.js';
import { useSaveEnvironment } from '@/settings/use-environment.js';
import { useSaveSettings } from '@/settings/use-settings.js';

/** The tools one agent holds at one permission, as a line. */
function toolsAt(entry: AgentEntry, wanted: ToolPermission): string {
  return Object.entries(entry.tools)
    .filter(([, permission]) => permission === wanted)
    .map(([name]) => name)
    .join(', ');
}

interface Fact {
  readonly label: string;
  readonly value: string;
}

function Facts({ facts }: { readonly facts: readonly Fact[] }): JSX.Element {
  return (
    <dl className="preset__facts">
      {facts.map((fact) => (
        <div key={fact.label} className="preset__fact">
          <dt>{fact.label}</dt>
          <dd>{fact.value}</dd>
        </div>
      ))}
    </dl>
  );
}

function PresetContainerCard({
  environment,
}: {
  readonly environment: EnvironmentDefinition;
}): JSX.Element {
  const { t } = useTranslation();
  const { memoryMb, cpus } = environment.limits;

  return (
    <Section
      title={t('presets.container')}
      description={t('presets.containerDesc', { name: environment.name })}
    >
      <Facts
        facts={[
          { label: t('presets.image'), value: environment.image },
          {
            label: t('presets.limits'),
            value: t('presets.limitsValue', { memory: memoryMb, cpus }),
          },
          { label: t('presets.network'), value: t('presets.noNetwork') },
        ]}
      />
      <pre className="preset__prompt">{environment.prompt?.trim()}</pre>
    </Section>
  );
}

function PresetAgentCard({
  id,
  entry,
}: {
  readonly id: string;
  readonly entry: AgentEntry;
}): JSX.Element {
  const { t } = useTranslation();
  const facts = [
    { label: t('presets.allow'), value: toolsAt(entry, 'allow') },
    { label: t('presets.ask'), value: toolsAt(entry, 'ask') },
    {
      label: t('presets.delegates'),
      value: entry.subagents.map((to) => to.id).join(', '),
    },
  ].filter((fact) => fact.value !== '');

  return (
    <Section
      title={entry.label === '' ? id : entry.label}
      {...(entry.label === '' ? {} : { description: id })}
    >
      {facts.length > 0 && <Facts facts={facts} />}
      <pre className="preset__prompt">{entry.systemPrompt.trim()}</pre>
      {entry.subagents
        .filter((to) => to.prompt !== '')
        .map((to) => (
          <p key={to.id} className="settings-field__hint">
            {`${to.id}: ${to.prompt}`}
          </p>
        ))}
    </Section>
  );
}

function PresetReview({
  plan,
}: {
  readonly plan: PresetPreviewResponse;
}): JSX.Element {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const settings = useSaveSettings();
  const container = useSaveEnvironment();
  const { preset, agents, conflicts, environment, replacesEnvironment } = plan;
  const replaces = [
    ...conflicts,
    ...(replacesEnvironment
      ? [t('presets.environmentNamed', { name: preset.id })]
      : []),
  ];

  const saveAgents = (): void => {
    settings.save(
      { agents: { list: agents } },
      {
        onSuccess: () => {
          void navigate({ to: '/agents' });
        },
      },
    );
  };

  return (
    <>
      <div className="cluster page__header">
        <h2 className="page__title">
          {preset.label === '' ? preset.id : preset.label}
        </h2>
        <span className="data-list__code">{preset.version}</span>
        <span className="spacer" />
        <Button
          variant="primary"
          disabled={settings.saving || container.saving}
          onClick={() => {
            // First, because the server refuses an agent that names an
            // environment it does not have.
            if (environment === undefined) saveAgents();
            else container.save(environment, { onSuccess: saveAgents });
          }}
        >
          {replaces.length === 0
            ? t('presets.install')
            : t('presets.replaceAndInstall')}
        </Button>
      </div>
      {preset.description !== '' && (
        <p className="page__note">{preset.description}</p>
      )}
      {replaces.length > 0 && (
        <NoticeBlock
          tone="warning"
          icon={TriangleAlert}
          title={t('presets.conflictTitle')}
          message={t('presets.conflict', { names: replaces.join(', ') })}
        />
      )}
      {environment !== undefined && (
        <PresetContainerCard environment={environment} />
      )}
      {Object.entries(agents).map(([id, entry]) => (
        <PresetAgentCard key={id} id={id} entry={entry} />
      ))}
    </>
  );
}

export function PresetInstallRoute(): JSX.Element {
  const { t } = useTranslation();
  const [url, setUrl] = useState('');
  const fileInput = useRef<HTMLInputElement>(null);
  const preview = useMutation({
    mutationFn: (request: PresetPreviewRequest) => api.previewPreset(request),
  });

  const onSubmit = (event: SubmitEvent): void => {
    event.preventDefault();
    preview.mutate({ from: 'url', url: url.trim() });
  };

  return (
    <div className="stack page page--wide">
      <div className="editor__head">
        <Link to="/agents" className="page__back">
          <ArrowLeft aria-hidden="true" />
          {t('agents.title')}
        </Link>
        <PageTitle title={t('presets.title')} />
        <h1 className="page__title">{t('presets.title')}</h1>
      </div>

      <Section
        title={t('presets.source')}
        description={t('presets.sourceDesc')}
      >
        <form className="stack" onSubmit={onSubmit}>
          <TextField
            label={t('presets.address')}
            hint={t('presets.addressHint')}
            type="url"
            value={url}
            placeholder="https://"
            error={preview.error?.message}
            onValueChange={setUrl}
          />
          <div className="cluster">
            <Button
              type="submit"
              disabled={url.trim() === '' || preview.isPending}
            >
              {t('presets.review')}
            </Button>
            <Button
              disabled={preview.isPending}
              onClick={() => {
                fileInput.current?.click();
              }}
            >
              <FileUp />
              {t('presets.chooseFile')}
            </Button>
            <input
              ref={fileInput}
              type="file"
              accept=".yaml,.yml"
              aria-label={t('presets.file')}
              className="sr-only"
              onChange={(event) => {
                const file = event.target.files?.[0];
                // Reset, or choosing the same file again is not a change.
                event.target.value = '';
                if (file === undefined) return;
                void file.text().then((text) => {
                  preview.mutate({ from: 'text', text });
                });
              }}
            />
          </div>
        </form>
      </Section>

      {preview.data !== undefined && <PresetReview plan={preview.data} />}
    </div>
  );
}
