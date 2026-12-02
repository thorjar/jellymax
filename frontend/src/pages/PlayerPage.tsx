import { useEffect, useRef, useState } from "react";
import { Link, useNavigate } from "react-router-dom";
import { api } from "../api/client";
import type { Item } from "../api/types";
import { EpisodeNavigation } from "../components/EpisodeNavigation";
import { Player } from "../components/Player";
import { Spinner } from "../components/Spinner";

export function PlayerPage({ id }: { id?: string }) {
  const navigate = useNavigate();
  const [item, setItem] = useState<Item | null>(null);
  const [pictureInPicture, setPictureInPicture] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const frame = useRef<HTMLDivElement>(null);
  const episodeSwitch = useRef<{ from: string; to: string }>();
  const switching = id === episodeSwitch.current?.from && item?.Id === episodeSwitch.current?.to;
  const activeItem = item && (item.Id === id || switching || (!id && pictureInPicture)) ? item : null;

  useEffect(() => {
    if (id === episodeSwitch.current?.to) episodeSwitch.current = undefined;
    if (!id || switching || item?.Id === id) return;
    let cancelled = false;
    setPictureInPicture(false);
    setError(null);
    api
      .getItem(id)
      .then((data) => {
        if (!cancelled) setItem(data);
      })
      .catch((e) => {
        if (!cancelled) setError(e instanceof Error ? e.message : String(e));
      });
    return () => {
      cancelled = true;
    };
  }, [id, item?.Id, switching]);

  useEffect(() => {
    if (!id && !pictureInPicture) {
      setItem(null);
      setError(null);
    }
    if (frame.current) frame.current.inert = !id;
  }, [id, pictureInPicture]);

  if (!id && !activeItem) return null;

  return (
    <section>
      {id ? <><Link to={`/items/${activeItem?.Id ?? id}`} className="mb-4 inline-flex items-center gap-1.5 text-sm
        text-ink-muted hover:text-ink">
        ← Back to item
      </Link>
      {error && (
        <div className="rounded-xl border border-danger/40 bg-danger/10 px-4 py-3 text-sm
          text-danger" role="alert">
          {error}
        </div>
      )}
      {!activeItem && !error && <Spinner label="Loading item…" />}
      {activeItem?.Type === "Episode" && <EpisodeNavigation item={activeItem} playback />}
      {activeItem?.IsFolder && <Link to={`/items/${activeItem.Id}`}>Browse {activeItem.Name}</Link>}
      </> : activeItem && <Link to={`/play/${activeItem.Id}`} className="btn mb-4">
        Return to player
      </Link>}
      {/* Keep the video in the document while the browser owns its PiP window. */}
      <div ref={frame} aria-hidden={!id}
        className={id ? undefined : "pointer-events-none fixed right-full top-0 w-[min(100vw,72rem)]"}>
        {activeItem && !activeItem.IsFolder && <Player item={activeItem} onPictureInPictureChange={setPictureInPicture} onItemChange={(next) => {
        if (id) episodeSwitch.current = { from: id, to: next.Id };
        setItem(next);
        navigate(`/play/${next.Id}`, { replace: true });
        }} />}
      </div>
    </section>
  );
}
