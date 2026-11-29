import { useEffect, useState } from "react";
import { openHostPath } from "../lib/openPath";
import { FolderIcon } from "./icons";

/** Folder glyph on a host bind mount. A path the container's config still names but the host
 *  no longer has turns the glyph red with the reason in its title, instead of a click that
 *  looks like it did nothing; pressing it again retries. */
export function OpenInFinder({ path, size = 14 }: { path: string; size?: number }) {
  const [error, setError] = useState<string | null>(null);
  useEffect(() => { setError(null); }, [path]);
  const title = error ? `Could not open ${path}: ${error}` : `Open ${path} in Finder`;
  return (
    <button
      type="button"
      className={error ? "icon-plain inv-open danger-text" : "icon-plain inv-open"}
      title={title}
      aria-label="Open folder in Finder"
      onClick={() => { openHostPath(path).then(() => setError(null), (e) => setError(String(e))); }}
    >
      <FolderIcon size={size} />
    </button>
  );
}
