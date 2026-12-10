import { translate } from "@/lib/i18n";
import { lazy, Suspense, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { toast } from "sonner";
import { teamPairCancel, teamPairState, type TeamPairEvent } from "@/lib/api";

const TeamPairingView = lazy(() =>
  import("@/components/TeamPairingView").then((m) => ({ default: m.TeamPairingView })),
);

/** The browser-approval prompt for a Teams connection link. It follows the pairing
 * attempt: it closes as soon as pairing ends, success opens Teams, and a failure
 * replaces it with the reason. Hiding it leaves pairing running. */
export function TeamPairingDialog({ onConnected }: { onConnected: () => void }) {
  const [shown, setShown] = useState<TeamPairEvent | null>(null);
  const [cancelling, setCancelling] = useState(false);
  // The prompt mounts on the first attempt and then stays, so closing animates.
  const [opened, setOpened] = useState(false);
  if (shown !== null && !opened) setOpened(true);
  // The latest callback, so the subscription below runs once per mount.
  const connected = useRef(onConnected);
  useEffect(() => {
    connected.current = onConnected;
  });

  useEffect(() => {
    let active = true;
    const apply = (event: TeamPairEvent) => {
      if (!active) return;
      setCancelling(false);
      if (event.state === "connected") {
        setShown(null);
        toast.success(translate("Toolport is signed in to sync."));
        connected.current();
      } else if (event.state === "cancelled") {
        setShown(null);
        toast(translate("Connection request cancelled."));
      } else {
        setShown(event);
      }
    };
    void teamPairState()
      .then((event) => {
        if (event) apply(event);
      })
      .catch(() => {});
    const unlisten = listen<TeamPairEvent>("team-pair", (event) => apply(event.payload));
    return () => {
      active = false;
      void unlisten.then((stop) => stop());
    };
  }, []);

  const hide = () => setShown(null);
  const cancel = async () => {
    setCancelling(true);
    try {
      await teamPairCancel();
    } catch {
      setCancelling(false);
    }
  };

  if (!opened) return null;
  return (
    <Suspense fallback={null}>
      <TeamPairingView
        shown={shown}
        cancelling={cancelling}
        hide={hide}
        cancel={cancel}
      />
    </Suspense>
  );
}
