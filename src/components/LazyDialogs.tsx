import { lazy, Suspense, useState, type ComponentProps } from "react";

// Dialogs that only open on a user action or a rare event load in their own
// chunks instead of the startup bundle.

const ImportReviewDialog = lazy(() =>
  import("@/components/ImportReviewDialog").then((m) => ({
    default: m.ImportReviewDialog,
  })),
);
const AddClientLocationDialog = lazy(() =>
  import("@/components/AddClientLocationDialog").then((m) => ({
    default: m.AddClientLocationDialog,
  })),
);
const LaunchSetupDialog = lazy(() =>
  import("@/components/LaunchSetupDialog").then((m) => ({
    default: m.LaunchSetupDialog,
  })),
);

type ImportReviewDialogProps = ComponentProps<
  typeof import("@/components/ImportReviewDialog").ImportReviewDialog
>;
type AddClientLocationDialogProps = ComponentProps<
  typeof import("@/components/AddClientLocationDialog").AddClientLocationDialog
>;
type LaunchSetupDialogProps = ComponentProps<
  typeof import("@/components/LaunchSetupDialog").LaunchSetupDialog
>;

/** Renders nothing while closed, exactly like the dialog itself. */
export function LazyImportReviewDialog(props: ImportReviewDialogProps) {
  if (!props.open) return null;
  return (
    <Suspense fallback={null}>
      <ImportReviewDialog {...props} />
    </Suspense>
  );
}

/**
 * Mounts on first open and then stays mounted, so closing keeps its animation and
 * the fields keep what was chosen, as when it was always mounted.
 */
export function LazyAddClientLocationDialog(props: AddClientLocationDialogProps) {
  const [opened, setOpened] = useState(props.open);
  if (props.open && !opened) setOpened(true);
  if (!opened && !props.open) return null;
  return (
    <Suspense fallback={null}>
      <AddClientLocationDialog {...props} />
    </Suspense>
  );
}

/** Opened from a server row, never at startup; its trigger shows while it loads. */
export function LazyLaunchSetupDialog(props: LaunchSetupDialogProps) {
  return (
    <Suspense fallback={props.trigger ?? null}>
      <LaunchSetupDialog {...props} />
    </Suspense>
  );
}
