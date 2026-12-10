import { useI18n } from "@/lib/i18n";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import type { TeamPairEvent } from "@/lib/api";

/** The prompt itself, loaded only once a pairing attempt shows it. State and the
 * pairing subscription stay in `TeamPairingDialog`. */
export function TeamPairingView({
  shown,
  cancelling,
  hide,
  cancel,
}: {
  shown: TeamPairEvent | null;
  cancelling: boolean;
  hide: () => void;
  cancel: () => void;
}) {
  const { t } = useI18n();
  return (
    <Dialog open={shown !== null} onOpenChange={(open) => !open && hide()}>
      <DialogContent className="sm:max-w-md" showCloseButton={false}>
        {shown?.state === "failed" ? (
          <>
            <DialogHeader>
              <DialogTitle>{t("Connection not completed")}</DialogTitle>
              <DialogDescription>
                {shown.message}{" "}
                {t(
                  "Nothing was connected. Start again from the sync website when you are ready.",
                )}
              </DialogDescription>
            </DialogHeader>
            <DialogFooter>
              <Button onClick={hide}>{t("Close")}</Button>
            </DialogFooter>
          </>
        ) : (
          <>
            <DialogHeader>
              <DialogTitle>{t("Approve this device in your browser")}</DialogTitle>
              <DialogDescription>
                {t("Device check:")}
                <span className="font-mono">{shown?.check}</span>
                {t(
                  ". Approve only if the browser shows this same check, the intended setup and your account. This request expires in five minutes. You can hide this message; Toolport finishes connecting when you approve.",
                )}
              </DialogDescription>
            </DialogHeader>
            <DialogFooter>
              <Button variant="destructive" onClick={cancel} disabled={cancelling}>
                {cancelling ? t("Cancelling…") : t("Cancel request")}
              </Button>
              <Button onClick={hide}>{t("Hide")}</Button>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}
