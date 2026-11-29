import { invoke } from "@tauri-apps/api/core";

/** Opens a host folder in Finder. Only an absolute path leaves the app; the command rejects
 *  a relative name, a flag and a URL scheme, so a volume name never reaches `open`. */
export function openHostPath(path: string): Promise<string> {
  return invoke<string>("open_path_cmd", { path });
}

/** A volume's source is a name inside the VM; only a bind mount names a host folder. */
export function isHostPath(kind: string, source: string): boolean {
  return kind === "bind" && source.startsWith("/");
}
