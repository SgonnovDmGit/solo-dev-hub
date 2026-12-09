import { invoke } from '@tauri-apps/api/core';
import type { Project, Repository } from '$lib/types';

// ── Project commands ──────────────────────────────────────────────────────────

export async function createProject(name: string, description?: string, projectType: 'standard' | 'microservice' | 'codex' = 'standard'): Promise<Project> {
  return invoke<Project>('create_project', { name, description: description ?? null, projectType });
}

export async function listProjects(): Promise<Project[]> {
  return invoke<Project[]>('list_projects');
}

export interface SharedTopologyView {
  identity: {
    owner: string;
    pointer: { format: number; project_uuid: string; anchor: string; dev_ref: string };
  };
  anchor_revision: string;
  source_revision: string;
  unavailable_reason: string | null;
  source_repo: string;
  source_role: string | null;
  display_name: string;
  parts: { github: string; role: string }[];
  microservices: { server: string; microservice_server: string; name: string }[];
}

export function listSharedTopology(projectId: number | null, repoId: number | null): Promise<SharedTopologyView[]> {
  return invoke('list_shared_topology', { projectId, repoId });
}

export interface TopologyEvidenceRequest {
  request_id: string;
  account: string;
  project_id: number;
  destination: string;
  repos: { full_name: string; github_id: number | null }[];
  private_anchor_review?: { branch: string; non_public_repos: string[] };
}

export interface TopologyEvidence {
  account: { login: string; id: number } | null;
  repos: {
    full_name: string;
    github_id: number;
    can_administer: boolean;
    visibility: 'public' | 'private' | 'internal' | 'unknown';
  }[];
  approve_private_anchor?: boolean;
}

export function listTopologyEvidenceRequests(): Promise<TopologyEvidenceRequest[]> {
  return invoke('list_topology_evidence_requests');
}

export function submitTopologyEvidence(requestId: string, evidence: TopologyEvidence): Promise<void> {
  return invoke('submit_topology_evidence', { requestId, evidence });
}

export type TopologyPublicationStatus = 'checking' | 'unknown' | 'wider_audience' | 'approval_required';

export function topologyPublicationStatus(repoId: number | null, projectId: number | null): Promise<TopologyPublicationStatus | null> {
  return invoke('topology_publication_status', { repoId, projectId });
}

export async function updateProject(
  id: number,
  name: string,
  description?: string
): Promise<Project> {
  return invoke<Project>('update_project', { id, name, description: description ?? null });
}

export async function deleteProject(id: number): Promise<void> {
  return invoke<void>('delete_project', { id });
}

// T-000136: toggle the per-project auto-sync opt-in flag.
export async function setProjectAutoSync(projectId: number, enabled: boolean): Promise<void> {
  return invoke<void>('set_project_auto_sync', { projectId, enabled });
}

// ── Microservice connection commands (F-012) ────────────────────────────────

export async function connectMicroservice(projectId: number, microserviceProjectId: number): Promise<void> {
  return invoke<void>('connect_microservice', { projectId, microserviceProjectId });
}

export async function disconnectMicroservice(projectId: number, microserviceProjectId: number): Promise<void> {
  return invoke<void>('disconnect_microservice', { projectId, microserviceProjectId });
}

export async function listProjectMicroservices(projectId: number): Promise<number[]> {
  return invoke<number[]>('list_project_microservices', { projectId });
}

export async function listMicroserviceProjects(): Promise<Project[]> {
  return invoke<Project[]>('list_microservice_projects');
}

export async function listParentsOfMicroservice(msProjectId: number): Promise<Project[]> {
  return invoke<Project[]>('list_parents_of_microservice', { msProjectId });
}

export async function updateProjectType(id: number, newType: 'standard' | 'microservice' | 'codex'): Promise<Project> {
  return invoke<Project>('update_project_type', { id, newType });
}

// ── Codex connection commands (T-000168) ────────────────────────────────────
// Codices connect through the same project_microservices edge as microservices;
// disconnect reuses disconnectMicroservice (it just deletes the edge).

export async function connectCodex(projectId: number, codexProjectId: number): Promise<void> {
  return invoke<void>('connect_codex', { projectId, codexProjectId });
}

export async function listConnectedCodices(projectId: number): Promise<number[]> {
  return invoke<number[]>('list_connected_codices', { projectId });
}

export async function listCodexProjects(): Promise<Project[]> {
  return invoke<Project[]>('list_codex_projects');
}

export async function serverRepoOfMicroservice(msProjectId: number): Promise<Repository> {
  return invoke<Repository>('server_repo_of_microservice', { msProjectId });
}
