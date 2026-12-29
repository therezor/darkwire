/**
 * The route tree.
 *
 * Written in TypeScript rather than generated from a file convention: the
 * generated route tree is a build artefact that has to be committed or
 * regenerated, and it buys convenience the routes here do not need. This
 * file is the whole map of the application.
 *
 * The root route is the shell, so navigation never remounts the sidebar, the
 * header or the WebSocket that hangs off them.
 *
 * Only the chat and the sessions list are in the first bundle. Every other
 * screen is a chunk fetched on first visit, so opening a conversation does not
 * parse the editors and settings panels it never shows.
 */

import {
  createRootRoute,
  createRoute,
  createRouter,
  lazyRouteComponent,
  Outlet,
  redirect,
} from '@tanstack/react-router';
import type { JSX } from 'react';
import { z } from 'zod';

import { ErrorScreen } from './error-screen.js';
import { Shell } from './shell.js';
import { ChatRoute } from '@/routes/chat.js';
import { NotFoundRoute } from '@/routes/not-found.js';

const rootRoute = createRootRoute({
  component: (): JSX.Element => (
    <Shell>
      <Outlet />
    </Shell>
  ),
  notFoundComponent: NotFoundRoute,
});

/**
 * The root is a session nobody has spoken in yet. Once the server names it,
 * the URL becomes `/sessions/<key>`.
 *
 * `?session=` is the address this route used to carry. A bookmark or a shared
 * link still lands here, so it is validated and forwarded rather than ignored.
 */
const legacySessionSearch = z.object({
  session: z.string().min(1).optional(),
});

const chatRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/',
  validateSearch: legacySessionSearch,
  beforeLoad: ({ search }) => {
    if (search.session !== undefined) {
      redirect({
        to: '/sessions/$sessionKey',
        params: { sessionKey: search.session },
        replace: true,
        throw: true,
      });
    }
  },
  component: ChatRoute,
});

/**
 * One session. The key is a path segment rather than a query parameter, so
 * the address reads as the thing it names and a tab, a bookmark and a link
 * all carry it the way they carry an agent's or a workspace's id.
 */
const sessionRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/sessions/$sessionKey',
  component: ChatRoute,
});

/**
 * The directory the file browser is showing, and the settings panel that is
 * open. Both are in the URL for the same reason `?session=` is: they are the
 * whole state of the screen, so a reload, a link and the Back button all work
 * without a store to keep in step with them.
 */
const filesSearchSchema = z.object({
  path: z.string().optional(),
  /**
   * Which workspace the path is in.
   *
   * In the URL rather than only in the workspace context, so a link to a file
   * is complete: half an address in someone else's `localStorage` is not a
   * shareable link. Absent means the workspaces directory, which is the top of
   * the tree the page browses and the parent of every workspace's folder.
   */
  workspace: z.string().optional(),
  /**
   * The file open on top of that listing, if one is.
   *
   * Here for the reason the directory is, and for one more: it is what lets a
   * row be an `<a href>` like every other CRUD list in the app. A dialog whose
   * subject lives in component state can only be opened by a `<button>` — not
   * middle-clickable, not openable in a new tab, and gone on reload.
   */
  file: z.string().optional(),
});
const settingsSearchSchema = z.object({ panel: z.string().optional() });

const filesRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/files',
  validateSearch: filesSearchSchema,
  component: lazyRouteComponent(
    () => import('@/routes/files.js'),
    'FilesRoute',
  ),
});

const notificationsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/notifications',
  component: lazyRouteComponent(
    () => import('@/routes/notifications.js'),
    'NotificationsRoute',
  ),
});

const settingsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings',
  validateSearch: settingsSearchSchema,
  component: lazyRouteComponent(
    () => import('@/routes/settings.js'),
    'SettingsRoute',
  ),
});

const agentsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/agents',
  component: lazyRouteComponent(
    () => import('@/agents/agents-page.js'),
    'AgentsRoute',
  ),
});

/**
 * No search schema: unlike Files, nothing about this page's location varies.
 * The filter and the sort are how the list is being read rather than where the
 * reader is, and there is no directory to be in.
 */
const workspacesRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/workspaces',
  component: lazyRouteComponent(
    () => import('@/routes/workspaces.js'),
    'WorkspacesRoute',
  ),
});

/**
 * The conversations list. No search schema, for the same reason Workspaces has
 * none: the filter, the sort and the page are how the list is being read rather
 * than where the reader is.
 */
const sessionsRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/sessions',
  component: lazyRouteComponent(
    () => import('@/sessions/sessions-page.js'),
    'SessionsRoute',
  ),
});

/** Creating an agent, on the same form that edits one. */
const agentCreateRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/agents/new',
  component: lazyRouteComponent(
    () => import('@/agents/agent-editor.js'),
    'AgentCreateRoute',
  ),
});

/** Two segments past `/agents`, so no agent's id can shadow it. */
const presetInstallRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/agents/new/preset',
  component: lazyRouteComponent(
    () => import('@/agents/preset-page.js'),
    'PresetInstallRoute',
  ),
});

const agentEditorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/agents/$agentId',
  component: lazyRouteComponent(
    () => import('@/agents/agent-editor.js'),
    'AgentEditorRoute',
  ),
});

/** A sibling of `/workspaces`, exactly as the agent editor is of `/agents`. */
/** Creating a workspace, on the same form that edits one. */
const workspaceCreateRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/workspaces/new',
  component: lazyRouteComponent(
    () => import('@/workspaces/workspace-editor.js'),
    'WorkspaceCreateRoute',
  ),
});

const workspaceEditorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/workspaces/$workspaceId',
  component: lazyRouteComponent(
    () => import('@/workspaces/workspace-editor.js'),
    'WorkspaceEditorRoute',
  ),
});

/**
 * Under `/settings` rather than at the top level, because that is where the
 * list it belongs to lives — the back link returns to `?panel=providers`. A
 * sibling of `/settings` rather than a child route, exactly as the agent editor
 * is a sibling of `/agents`: the panel has a search schema this page does not
 * share, and nesting would make an endpoint's URL carry the list's tab.
 */
/** Adding an endpoint, on the same form that edits one. */
const providerCreateRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/providers/new',
  component: lazyRouteComponent(
    () => import('@/settings/provider-editor.js'),
    'ProviderCreateRoute',
  ),
});

const providerEditorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/providers/$instanceId',
  component: lazyRouteComponent(
    () => import('@/settings/provider-editor.js'),
    'ProviderEditorRoute',
  ),
});

/** Adding an MCP server, on the same form that edits one. */
const mcpCreateRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/mcp/new',
  component: lazyRouteComponent(
    () => import('@/settings/mcp-editor.js'),
    'McpCreateRoute',
  ),
});

const mcpEditorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/mcp/$serverId',
  component: lazyRouteComponent(
    () => import('@/settings/mcp-editor.js'),
    'McpEditorRoute',
  ),
});

/** Authoring an environment, on the same form that edits one. */
const environmentCreateRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/environments/new',
  component: lazyRouteComponent(
    () => import('@/settings/environment-editor.js'),
    'EnvironmentCreateRoute',
  ),
});

const environmentEditorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/settings/environments/$name',
  component: lazyRouteComponent(
    () => import('@/settings/environment-editor.js'),
    'EnvironmentEditorRoute',
  ),
});

const automationRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/automation',
  component: lazyRouteComponent(
    () => import('@/automation/automation-page.js'),
    'AutomationRoute',
  ),
});

/**
 * Creating a job.
 *
 * A route rather than a dialog, so nothing is written until Save. Declared
 * before the `$jobId` route below for readability only — the router ranks a
 * static segment above a dynamic one regardless of order, so `/automation/new`
 * cannot be swallowed as a job called "new".
 */
const jobCreateRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/automation/new',
  component: lazyRouteComponent(
    () => import('@/automation/job-editor.js'),
    'JobCreateRoute',
  ),
});

/** The job editor, a sibling of `/automation` exactly as the agent editor is. */
const jobEditorRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/automation/$jobId',
  component: lazyRouteComponent(
    () => import('@/automation/job-editor.js'),
    'JobEditorRoute',
  ),
});

const tokensRoute = createRoute({
  getParentRoute: () => rootRoute,
  path: '/tokens',
  component: lazyRouteComponent(
    () => import('@/routes/tokens.js'),
    'TokensRoute',
  ),
});

const routeTree = rootRoute.addChildren([
  chatRoute,
  sessionRoute,
  agentsRoute,
  agentCreateRoute,
  presetInstallRoute,
  agentEditorRoute,
  sessionsRoute,
  workspacesRoute,
  workspaceCreateRoute,
  workspaceEditorRoute,
  filesRoute,
  notificationsRoute,
  settingsRoute,
  providerCreateRoute,
  providerEditorRoute,
  mcpCreateRoute,
  mcpEditorRoute,
  environmentCreateRoute,
  environmentEditorRoute,
  automationRoute,
  jobCreateRoute,
  jobEditorRoute,
  tokensRoute,
]);

// Inferred: `createRouter` returns a `RouterCore`, not the `Router` subclass.
export function createAppRouter() {
  return createRouter({
    routeTree,
    defaultPreload: 'intent',
    // A route that throws keeps the header and sidebar around its error.
    defaultErrorComponent: ({ error }) => <ErrorScreen error={error} />,
  });
}

declare module '@tanstack/react-router' {
  interface Register {
    router: ReturnType<typeof createAppRouter>;
  }
}
