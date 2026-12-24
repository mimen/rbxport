/** Which builds can work together. The same number as `src-tauri/src/fork/compat.rs`, which says when to raise it. */
export const COMPAT = 1;

/** Must match `compat.rs`. */
export const COMPAT_HEADER = "x-rbxport-compat";

/** What a host's `/version` says. A host from before the number existed sends no `compat`. */
export interface HostBuild {
  version: string;
  compat?: number;
  /** Differs each time the host's app starts. */
  run?: string;
}

/** Why this build cannot use that host, naming the Mac to update, or null when it can. */
export function mismatch(host: HostBuild, version: string, hostName: string): string | null {
  if (host.compat === undefined ? host.version === version : host.compat === COMPAT) return null;
  return (host.compat ?? 0) < COMPAT
    ? `Update rbxport on ${hostName}. It runs ${host.version}, and this Mac runs the newer ${version}.`
    : `Update rbxport on this Mac. It runs ${version}, and ${hostName} runs the newer ${host.version}.`;
}
