import { invoke } from '@tauri-apps/api/core';
import type {
  AgentAvatarRef,
  AgentCraftFile,
  ExecutionCapabilityConfig,
  McpCatalogEntry,
  McpOAuthStartResponse,
  McpServerResponse,
  SandboxStatus,
  SkillCatalogResponse,
  SkillDefinition,
  SkillSourceResponse,
  StartMcpOAuthLoginRequest,
  WorkspaceAgentCreateRequest,
  WorkspaceAgentDetail,
  WorkspaceAgentUpdateError,
  WorkspaceAgentUpdateRequest,
} from '../generated/bindings';
import { StaleAgentError } from './errors';

/**
 * CLAI backend API client.
 *
 * This module provides a TypeScript interface to the Tauri backend.
 * All API calls are routed through Rust via invoke handlers.
 *
 * Return types use generated bindings where available; surfaces without a
 * binding yet are typed `unknown` and shaped by their (typed) consumers.
 * Request payloads are typed `unknown` — callers build them and the Rust
 * side validates; tighten to binding request types when those consumers
 * are revisited.
 */

// ============================================================================
// Error Handling
// ============================================================================

/**
 * Handle API errors. Always throws, so callers can treat the catch path as
 * unreachable (`never`).
 */
const handleApiError = (error: unknown, operation: string): never => {
  const errorMessage = String(error);
  throw new Error(`${operation}: ${errorMessage}`);
};

// ============================================================================
// Shared agent library (app-level definitions)
// ============================================================================

/** One workspace that has a shared definition on its team. */
export interface AssignedWorkspace {
  workspaceId: string;
  title: string;
  workspaceAgentId: string;
  enabled: boolean;
}

export interface AgentDefinitionDetail {
  id: string;
  revision: number;
  archived: boolean;
  name: string;
  description: string;
  selectedSkillIds: string[];
  selectedMcpServerIds: string[];
  providerConnectionIds: string[];
  execution: unknown;
  enabled: boolean;
  /** The picked face; `null` for definitions saved before faces existed. */
  avatar: AgentAvatarRef | null;
  createdAt: number;
  updatedAt: number;
  assignedWorkspaces: AssignedWorkspace[];
}

/** A workspace-local grant, as stored on an assignment or the workspace. */
export interface PathGrantPayload {
  path: string;
  access: string;
  origin?: unknown;
}

export interface WorkspaceAssignmentPayload {
  id: string;
  agentDefinitionId: string;
  enabled: boolean;
  context: string;
  filesystemGrants: PathGrantPayload[];
  createdAt: number;
  updatedAt: number;
}

export interface WorkspaceTeamPolicy {
  context: string;
  filesystemGrants: PathGrantPayload[];
  assignments: WorkspaceAssignmentPayload[];
}

export const listAgentDefinitions = async (): Promise<AgentDefinitionDetail[]> => {
  try {
    return await invoke('agent_definitions_list');
  } catch (error) {
    return handleApiError(error, 'Failed to load the agent library');
  }
};

/**
 * Create or update a shared definition. `expectedRevision` must be the
 * revision the form was loaded from; the backend rejects a stale save rather
 * than overwriting a newer edit.
 */
/** Payload of `agent_definition_save`; mirrors `AgentDefinitionSaveRequest` in Rust. */
export interface AgentDefinitionSaveRequest {
  /** Absent when creating. */
  id?: string;
  /** Revision the form was loaded from; absent when creating. */
  expectedRevision?: number;
  name: string;
  description: string;
  selectedSkillIds: string[];
  selectedMcpServerIds: string[];
  providerConnectionIds: string[];
  execution: unknown;
  enabled: boolean;
  archived: boolean;
  /** Omit to keep the stored face; the behaviour form does not carry it. */
  avatar?: AgentAvatarRef;
}

export const saveAgentDefinition = async (request: AgentDefinitionSaveRequest): Promise<string> => {
  try {
    return await invoke('agent_definition_save', { request });
  } catch (error) {
    return handleApiError(error, 'Failed to save the shared agent');
  }
};

export const assignWorkspaceAgent = async (
  workspaceId: string,
  definitionId: string
): Promise<string> => {
  try {
    return await invoke('workspace_assign_agent', { workspaceId, definitionId });
  } catch (error) {
    return handleApiError(error, 'Failed to add the agent to this workspace');
  }
};

export const configureWorkspaceAssignment = async (
  workspaceId: string,
  assignment: WorkspaceAssignmentPayload
): Promise<WorkspaceAssignmentPayload> => {
  try {
    return await invoke('workspace_configure_assignment', { workspaceId, assignment });
  } catch (error) {
    return handleApiError(error, 'Failed to save the assignment');
  }
};

export const getWorkspaceTeamPolicy = async (
  workspaceId: string
): Promise<WorkspaceTeamPolicy> => {
  try {
    return await invoke('workspace_team_policy', { workspaceId });
  } catch (error) {
    return handleApiError(error, 'Failed to load workspace team settings');
  }
};

/**
 * `expectedContext` and `expectedFilesystemGrants` must be the values the page
 * was loaded with; the backend rejects a stale save rather than overwriting a
 * newer one.
 */
export const saveWorkspaceTeamPolicy = async (
  workspaceId: string,
  context: string,
  filesystemGrants: PathGrantPayload[],
  expectedContext: string,
  expectedFilesystemGrants: PathGrantPayload[]
): Promise<void> => {
  try {
    return await invoke('workspace_save_team_policy', {
      workspaceId,
      context,
      filesystemGrants,
      expectedContext,
      expectedFilesystemGrants,
    });
  } catch (error) {
    return handleApiError(error, 'Failed to save workspace team settings');
  }
};

// ============================================================================
// Agent craft (what a shared agent has learnt about its work)
// ============================================================================

// Unwrapped, unlike the rest of this module: the backend's errors already name
// the file and what failed, and the craft page shows them as they are.

/** Newest first; empty when the agent has written nothing yet. */
export const listAgentCraft = (definitionId: string): Promise<AgentCraftFile[]> =>
  invoke('agent_craft_list', { definitionId });

export const readAgentCraft = (definitionId: string, path: string): Promise<string> =>
  invoke('agent_craft_read', { definitionId, path });

/** Replaces the file with `content`, verbatim. */
export const writeAgentCraft = (definitionId: string, path: string, content: string): Promise<void> =>
  invoke('agent_craft_write', { definitionId, path, content });

export const deleteAgentCraft = (definitionId: string, path: string): Promise<void> =>
  invoke('agent_craft_delete', { definitionId, path });

// ============================================================================
// Workspace-Scoped Agent CRUD
// ============================================================================

export const workspaceGetAgent = async (
  workspaceId: string,
  agentId: string
): Promise<WorkspaceAgentDetail | null> => {
  try {
    return await invoke('workspace_get_agent', { workspaceId, agentId });
  } catch (error) {
    return handleApiError(error, 'Failed to load workspace agent');
  }
};

export const workspaceCreateAgent = async (
  request: WorkspaceAgentCreateRequest
): Promise<WorkspaceAgentDetail> => {
  try {
    return await invoke('workspace_create_agent', { request });
  } catch (error) {
    return handleApiError(error, 'Failed to create workspace agent');
  }
};

export const workspaceUpdateAgent = async (
  request: WorkspaceAgentUpdateRequest
): Promise<WorkspaceAgentDetail> => {
  try {
    return await invoke('workspace_update_agent', { request });
  } catch (error) {
    const failure = error as Partial<WorkspaceAgentUpdateError> | null;
    if (failure?.kind === 'stale') throw new StaleAgentError(failure.message ?? '');
    return handleApiError(failure?.message ?? error, 'Failed to update workspace agent');
  }
};

export const workspaceDeleteAgent = async (
  workspaceId: string,
  agentId: string
): Promise<void> => {
  try {
    return await invoke('workspace_delete_agent', { workspaceId, agentId });
  } catch (error) {
    return handleApiError(error, 'Failed to delete workspace agent');
  }
};

export const workspaceSetAgentEnabled = async (
  workspaceId: string,
  agentId: string,
  enabled: boolean
): Promise<unknown> => {
  try {
    return await invoke('workspace_set_agent_enabled', {
      request: { workspaceId, agentId, enabled },
    });
  } catch (error) {
    return handleApiError(error, 'Failed to update workspace agent status');
  }
};

export const workspaceAgentDefaultExecution = async (): Promise<ExecutionCapabilityConfig> => {
  try {
    return await invoke('workspace_agent_default_execution');
  } catch (error) {
    return handleApiError(error, 'Failed to load agent defaults');
  }
};

/** What the sandbox can enforce on this PC; settings enable controls from it. */
export const getSandboxStatus = async (): Promise<SandboxStatus> => {
  try {
    return await invoke('get_sandbox_status');
  } catch (error) {
    return handleApiError(error, 'Failed to load sandbox status');
  }
};

// ============================================================================
// Skill Catalog
// ============================================================================

export const getSkills = async (): Promise<SkillDefinition[]> => {
  try {
    return await invoke('skills_list');
  } catch (error) {
    return handleApiError(error, 'Failed to get skills');
  }
};

export const getSkillsCatalog = async (): Promise<SkillCatalogResponse> => {
  try {
    return await invoke('skills_catalog');
  } catch (error) {
    return handleApiError(error, 'Failed to get skill catalog');
  }
};

export const addSkillSource = async (request: unknown): Promise<SkillSourceResponse> => {
  try {
    return await invoke('skill_source_add', { request });
  } catch (error) {
    return handleApiError(error, 'Failed to add skill source');
  }
};

export const refreshSkillSource = async (id: string): Promise<unknown> => {
  try {
    return await invoke('skill_source_refresh', { id });
  } catch (error) {
    return handleApiError(error, 'Failed to refresh skill source');
  }
};

export const setSkillSourceEnabled = async (
  id: string,
  enabled: boolean
): Promise<unknown> => {
  try {
    return await invoke('skill_source_set_enabled', { request: { id, enabled } });
  } catch (error) {
    return handleApiError(error, 'Failed to update skill source');
  }
};

export const deleteSkillSource = async (id: string): Promise<void> => {
  try {
    return await invoke('skill_source_delete', { id });
  } catch (error) {
    return handleApiError(error, 'Failed to delete skill source');
  }
};

// ============================================================================
// MCP Server Management
// ============================================================================

export const getMcpServers = async (): Promise<McpServerResponse[]> => {
  try {
    return await invoke('get_mcp_servers');
  } catch (error) {
    return handleApiError(error, 'Failed to get MCP servers');
  }
};

export const getMcpServerCatalog = async (): Promise<McpCatalogEntry[]> => {
  try {
    return await invoke('get_mcp_server_catalog');
  } catch (error) {
    return handleApiError(error, 'Failed to get MCP server catalog');
  }
};

/**
 * The server's icon as a `data:` URL, or null when it has none to show.
 * Rejects when that is not known yet: ask again later.
 */
export const getMcpServerIcon = async (id: string): Promise<string | null> => {
  try {
    return await invoke('get_mcp_server_icon', { id });
  } catch (error) {
    return handleApiError(error, 'Failed to get MCP server icon');
  }
};

export const createMcpServer = async (request: unknown): Promise<McpServerResponse> => {
  try {
    return await invoke('create_mcp_server', { request });
  } catch (error) {
    return handleApiError(error, 'Failed to create MCP server');
  }
};

export const updateMcpServer = async (request: unknown): Promise<McpServerResponse> => {
  try {
    return await invoke('update_mcp_server', { request });
  } catch (error) {
    return handleApiError(error, 'Failed to update MCP server');
  }
};

export const deleteMcpServer = async (id: string): Promise<void> => {
  try {
    return await invoke('delete_mcp_server', { id });
  } catch (error) {
    return handleApiError(error, 'Failed to delete MCP server');
  }
};

export const startMcpOAuthLogin = async (
  request: StartMcpOAuthLoginRequest
): Promise<McpOAuthStartResponse> => {
  try {
    return await invoke('start_mcp_oauth_login', { request });
  } catch (error) {
    return handleApiError(error, 'Failed to start MCP OAuth login');
  }
};

export const finishMcpOAuthLogin = async (loginId: string): Promise<McpServerResponse> => {
  try {
    return await invoke('finish_mcp_oauth_login', { loginId });
  } catch (error) {
    return handleApiError(error, 'Failed to finish MCP OAuth login');
  }
};

export const cancelMcpOAuthLogin = async (loginId: string): Promise<void> => {
  try {
    return await invoke('cancel_mcp_oauth_login', { loginId });
  } catch (error) {
    return handleApiError(error, 'Failed to cancel MCP OAuth login');
  }
};

export const disconnectMcpOAuth = async (id: string): Promise<McpServerResponse> => {
  try {
    return await invoke('disconnect_mcp_oauth', { id });
  } catch (error) {
    return handleApiError(error, 'Failed to disconnect MCP OAuth');
  }
};
