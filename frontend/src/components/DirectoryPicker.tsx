import { useCallback, useEffect, useState } from "react";
import { api } from "../api/client";
import type { DirectoryChild } from "../api/types";
import { Spinner } from "./Spinner";

interface DirectoryPickerProps {
  open: boolean;
  savedFolders: string[];
  onClose: () => void;
  onSelect: (path: string) => void;
}

function displayPath(path: string): string {
  if (path.startsWith(String.raw`\\?\UNC` + "\\")) return "\\\\" + path.slice(8);
  if (/^\\\\\?\\[A-Za-z]:\\/.test(path)) return path.slice(4);
  return path;
}

// The media folder lives on the machine running the backend, so the browser
// cannot pick it with <input type="file">. This dialog walks the server's
// filesystem through the admin-only /Library/Paths endpoint.
export function DirectoryPicker({ open, savedFolders, onClose, onSelect }: DirectoryPickerProps) {
  const [current, setCurrent] = useState<string | null>(null);
  const [parent, setParent] = useState<string | null>(null);
  const [directories, setDirectories] = useState<DirectoryChild[]>([]);
  const [locations, setLocations] = useState<DirectoryChild[]>([]);
  const [manualPath, setManualPath] = useState("");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async (path?: string) => {
    setLoading(true);
    setCurrent(null);
    setError(null);
    try {
      const listing = await api.listDirectories(path);
      setCurrent(listing.Path ?? null);
      setManualPath(listing.Path ? displayPath(listing.Path) : "");
      setParent(listing.Parent ?? null);
      setDirectories(listing.Directories);
      if (!path && !listing.Path) setLocations(listing.Directories);
    } catch (e) {
      setDirectories([]);
      setParent(null);
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, []);

  // Every time the dialog opens, start from the server's default location.
  useEffect(() => {
    if (open) {
      setCurrent(null);
      setParent(null);
      setDirectories([]);
      setLocations([]);
      setManualPath("");
      void load();
    }
  }, [open, load]);

  if (!open) return null;
  const shortcuts = new Map(locations.map(location => [displayPath(location.Path), location]));
  for (const folder of savedFolders) {
    const name = displayPath(folder);
    if (!shortcuts.has(name)) shortcuts.set(name, { Name: name, Path: folder });
  }

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center p-4"
      onClick={onClose}>
      <div className="absolute inset-0 bg-black/60 backdrop-blur-sm" aria-hidden="true" />
      <div
        className="relative flex max-h-[85vh] w-full max-w-lg flex-col rounded-2xl border
          border-edge bg-surface shadow-2xl"
        role="dialog"
        aria-modal="true"
        aria-label="Choose a folder on the server"
        onClick={(event) => event.stopPropagation()}
      >
        <header className="flex items-center justify-between border-b border-edge px-5 py-4">
          <h2 className="font-semibold">Choose a folder on the server</h2>
          <button type="button" onClick={onClose} aria-label="Close"
            className="rounded-lg p-1.5 text-ink-muted hover:bg-surface-hover hover:text-ink">
            ✕
          </button>
        </header>
        <div className="flex-1 overflow-y-auto px-5 py-4">
          <p className="muted text-sm">
            Browse folders Jellymax can read on the server. In Docker, use the container path for each media mount.
          </p>
          <button type="button" className="btn mt-3" disabled={loading} onClick={() => void load()}>
            Drives and locations
          </button>
          {shortcuts.size > 0 && (
            <select className="input mt-2" aria-label="Switch drive or location"
              value="" disabled={loading} onChange={event => void load(event.target.value)}>
              <option value="" disabled>Switch drive or location…</option>
              {Array.from(shortcuts.values()).map(location => (
                <option key={location.Path} value={location.Path}>{displayPath(location.Name)}</option>
              ))}
            </select>
          )}
          <form className="mt-3 flex gap-2" onSubmit={event => {
            event.preventDefault();
            if (!loading && manualPath.trim()) void load(manualPath.trim());
          }}>
            <input className="input min-w-0 flex-1 font-mono text-xs" aria-label="Server folder path"
              placeholder={loading ? "Loading…" : "Enter a server folder path"} value={manualPath}
              disabled={loading} title={current ? displayPath(current) : undefined}
              onChange={event => setManualPath(event.target.value)} />
            <button type="submit" className="btn" disabled={loading || !manualPath.trim()}>Go</button>
          </form>
          {error ? (
            <div className="mt-3 rounded-lg border border-danger/40 bg-danger/10 px-3 py-2
              text-sm text-danger" role="alert">
              {error}
            </div>
          ) : loading ? (
            <div className="mt-6">
              <Spinner label="Loading folders…" />
            </div>
          ) : (
            <ul className="mt-3 overflow-hidden rounded-xl border border-edge
              bg-surface-raised">
              {parent && (
                <li>
                  <button type="button"
                    className="flex w-full items-center gap-2.5 border-b border-edge px-3
                      py-2.5 text-sm text-ink-muted hover:bg-surface-hover hover:text-ink"
                    onClick={() => load(parent)}>
                    ↰ <span className="truncate">.. (parent)</span>
                  </button>
                </li>
              )}
              {directories.length === 0 ? (
                <li className="px-3 py-6 text-center text-sm text-ink-muted">
                  {parent ? "No subdirectories here." : "No directories found."}
                </li>
              ) : (
                directories.map((directory, index) => (
                  <li key={directory.Path}>
                    <button type="button"
                      className={`flex w-full items-center gap-2.5 px-3 py-2.5 text-sm
                        hover:bg-surface-hover ${index < directories.length - 1
                          ? "border-b border-edge" : ""}`}
                      onClick={() => load(directory.Path)}>
                      <span aria-hidden="true">📁</span>
                      <span className="truncate">{directory.Name}</span>
                    </button>
                  </li>
                ))
              )}
            </ul>
          )}
        </div>
        <footer className="flex justify-end gap-2 border-t border-edge px-5 py-4">
          <button type="button" className="btn" onClick={onClose}>
            Cancel
          </button>
          <button type="button" className="btn btn-primary" disabled={loading || !current}
            onClick={() => current && onSelect(current)}>
            Use this folder
          </button>
        </footer>
      </div>
    </div>
  );
}
