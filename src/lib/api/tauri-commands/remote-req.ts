import { invoke } from '@tauri-apps/api/core';

export interface RemoteReqReview {
  request_id: string;
  server: string;
  microservice: string;
  anchor: string;
  writer: string;
}

export interface RemoteReqReviewStatus {
  status: 'checking' | 'ready' | 'blocked';
  writer_visibility: 'private' | 'public' | null;
  public_scope_allowed: boolean;
  detail: string | null;
}

export interface RemoteReqRequest {
  filename: string;
  sender: string;
  recipient: string;
  revision: string | null;
  closing: boolean;
  responded: boolean;
  public_candidate: string | null;
  public_path: string | null;
  public_review: PublicRemoteReqReview | null;
}

interface PublicRemoteReqReview {
  generation: string;
  body: string | null;
  binding: string;
}

export interface RemoteReqRoute {
  id: string;
  server: string;
  microservice: string;
  writer: string;
  status: string;
  revoked: boolean;
  participant: boolean;
  outbox: string;
  inbox: string;
  requests: RemoteReqRequest[];
}

export const prepareRemoteReq = (input: { projectId: number; microserviceProjectId?: number; link?: string }) =>
  invoke<RemoteReqReview>('prepare_remote_req', { input });
export const remoteReqReviewStatus = (requestId: string) =>
  invoke<RemoteReqReviewStatus>('remote_req_review_status', { requestId });
export const approveRemoteReq = (requestId: string, publicMetadata: boolean) =>
  invoke<string | null>('approve_remote_req', { requestId, publicMetadata });
export const listRemoteReq = (projectId: number) =>
  invoke<RemoteReqRoute[]>('list_remote_req', { projectId });
export const confirmRemoteReq = (projectId: number, id: string, filename: string, revision: string) =>
  invoke<void>('confirm_remote_req', { projectId, id, filename, revision });
export const revokeRemoteReq = (projectId: number, id: string) =>
  invoke<void>('revoke_remote_req', { projectId, id });
export const publishPublicRemoteReq = (projectId: number, id: string, filename: string, sender: string, revision: string, sharedReview: PublicRemoteReqReview | null) =>
  invoke<void>('publish_public_remote_req', { projectId, id, filename, sender, revision, sharedReview });
