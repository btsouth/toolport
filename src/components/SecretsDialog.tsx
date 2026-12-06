import { translate, useI18n, Trans, msg, type SourceMessage } from "@/lib/i18n";
import { SecretReferenceField } from "@/components/SecretReferenceField";
import { referenceProvider } from "@/lib/secretRefs";
import { useEffect, useRef, useState, type ReactNode } from "react";
import { Check, ExternalLink, KeyRound, Loader2, Plus, Trash2 } from "lucide-react";
import { toast } from "sonner";
import { toastError } from "@/lib/toast";
import { openExternal } from "@/lib/openUrl";
import {
  authenticateOauth,
  startOauthAttempt,
  cancelOauthAttempt,
  setClientCredentials,
  clearClientCredentials,
  hasClientSecret,
  clearAuthToken,
  deleteSecret,
  hasAuthToken,
  probeAuth,
  secretStatus,
  setAuthToken,
  setLaunchSecret,
  setSecret,
  setSecretReference,
} from "@/lib/api";
import { inputDisplayName } from "@/lib/inputDisplayName";
import type { AuthInfo, Registry, ServerEntry } from "@/lib/types";
import { Button } from "@/components/ui/button";
import { ConfirmDialog } from "@/components/ConfirmDialog";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

/** Turn a raw secret-store error into something actionable. On a headless or
 * keyring-less Linux box the backend surfaces an opaque Secret Service / D-Bus
 * string; explain in user terms that a running keyring is required. */
function secretErrorMessage(e: unknown): string {
  const msg = `${e}`;
  if (/secret service|freedesktop\.secret|keyring|dbus|d-bus/i.test(msg)) {
    return translate(
      "No system keyring found. Toolport keeps secrets in your OS keyring; on Linux that needs a running Secret Service (e.g. gnome-keyring or KWallet). Start and unlock one, then retry.",
    );
  }
  return msg;
}

/** Put focus on `target` after an action unless the user already moved it. */
function refocusIfLost(target: () => HTMLElement | null) {
  // Run after Radix has restored focus from a closing confirmation.
  setTimeout(() => {
    const active = document.activeElement as HTMLElement | null;
    const lost =
      !active ||
      active === document.body ||
      !active.isConnected ||
      (active as HTMLButtonElement).disabled ||
      active.getAttribute("role") === "dialog";
    const element = target();
    if (lost && element?.isConnected) element.focus();
  });
}

export interface SecretsDialogProps {
  server: ServerEntry;
  onSaved: (registry: Registry) => void;
  /** Custom trigger (defaults to the key icon). Use for a prominent "Authenticate" button. */
  trigger?: ReactNode;
  /** Called after any auth/secret change, so the caller can re-probe health. */
  onChanged?: () => void;
  /** Open on mount without a trigger, as from a row menu; `onClose` runs when it closes. */
  autoOpen?: boolean;
  onClose?: () => void;
}

/** Where to get the API key for known key-based (stdio) servers, keyed by env var. */
const KEY_HINTS: Record<string, { url: string; hint: SourceMessage }> = {
  RESEND_API_KEY: {
    url: "https://resend.com/api-keys",
    hint: msg("Create an API key in the Resend dashboard, then paste it here."),
  },
  OPENAI_API_KEY: {
    url: "https://platform.openai.com/api-keys",
    hint: msg("Create a secret key in the OpenAI dashboard, then paste it here."),
  },
  ANTHROPIC_API_KEY: {
    url: "https://console.anthropic.com/settings/keys",
    hint: msg("Create a key in the Anthropic console, then paste it here."),
  },
  GITHUB_TOKEN: {
    url: "https://github.com/settings/tokens",
    hint: msg(
      "Create a personal access token in GitHub developer settings, then paste it here.",
    ),
  },
  GITHUB_PERSONAL_ACCESS_TOKEN: {
    url: "https://github.com/settings/tokens",
    hint: msg(
      "Create a personal access token in GitHub developer settings, then paste it here.",
    ),
  },
  BRAVE_API_KEY: {
    url: "https://brave.com/search/api/",
    hint: msg("Create an API key in the Brave Search API dashboard, then paste it here."),
  },
};

/** A readable vendor name from an env-var key, e.g. RESEND_API_KEY -> "Resend". */
function vendorFromKey(key: string): string {
  const head = key.replace(/_(API_)?KEY$|_TOKEN$|_SECRET$/i, "").split("_")[0];
  if (!head) return translate("This server");
  return head.charAt(0).toUpperCase() + head.slice(1).toLowerCase();
}

export function SecretsDialog({
  server,
  onSaved,
  trigger,
  onChanged,
  autoOpen,
  onClose,
}: SecretsDialogProps) {
  const { t } = useI18n();
  const [open, setOpen] = useState(autoOpen ?? false);
  const [vaulted, setVaulted] = useState<Record<string, boolean>>({});
  // Whether the `secretStatus` probe succeeded. Failure must stay unknown
  // (SBS-841): an empty `vaulted` renders exactly like "nothing is saved" - no
  // badge, a first-time paste prompt, no Remove button - which is the lie the
  // backend now refuses to tell. Same rule as `ccSecretProbeError` (SBS-722).
  const [secretProbeError, setSecretProbeError] = useState(false);
  const [inputs, setInputs] = useState<Record<string, string>>({});
  const [newKey, setNewKey] = useState("");
  const [newValue, setNewValue] = useState("");
  const [newReference, setNewReference] = useState<string | undefined>();
  const [busyKey, setBusyKey] = useState<string | null>(null);
  const [authSet, setAuthSet] = useState(false);
  const [authProbeError, setAuthProbeError] = useState(false);
  const [authInput, setAuthInput] = useState("");
  const [oauthBusy, setOauthBusy] = useState(false);
  const [oauthMessage, setOauthMessage] = useState("");
  const oauthRef = useRef<{ id: Promise<string>; retired: boolean } | null>(null);
  const tokenInputRef = useRef<HTMLInputElement>(null);
  const clientDisclosureRef = useRef<HTMLButtonElement>(null);
  // Where focus goes once an action's result has rendered (the pressed button
  // may be gone by then).
  const focusAfterRender = useRef<(() => HTMLElement | null) | null>(null);
  const [focusRequest, setFocusRequest] = useState(0);
  useEffect(() => {
    const target = focusAfterRender.current;
    focusAfterRender.current = null;
    if (target) refocusIfLost(target);
  }, [focusRequest]);
  function focusAfterAction(target: () => HTMLElement | null) {
    focusAfterRender.current = target;
    setFocusRequest((n) => n + 1);
  }

  // Closing/unmounting retires UI ownership immediately. The backend id is
  // allocated first so even a queued worker can be cancelled without a race.
  useEffect(
    () => () => {
      const attempt = oauthRef.current;
      if (attempt) {
        attempt.retired = true;
        void attempt.id.then(cancelOauthAttempt).catch((e) => toastError(`${e}`));
      }
    },
    [],
  );
  // Headless (client-credentials) auth. `ccSecretSet` tracks only whether a
  // secret exists; the value is never read back out of the keychain.
  const [ccOpen, setCcOpen] = useState(false);
  const [ccBusy, setCcBusy] = useState(false);
  const [ccSecretSet, setCcSecretSet] = useState(false);
  // Whether the `hasClientSecret` probe succeeded. Failure must stay unknown:
  // treating it as "not stored" blocks a real vaulted secret with a first-time
  // prompt (SBS-722).
  const [ccSecretKnown, setCcSecretKnown] = useState(false);
  const [ccSecretProbeError, setCcSecretProbeError] = useState(false);
  const [ccClientId, setCcClientId] = useState("");
  const [ccSecret, setCcSecret] = useState("");
  const [ccScope, setCcScope] = useState("");
  const [ccMethod, setCcMethod] = useState("");
  const [authInfo, setAuthInfo] = useState<AuthInfo | null>(null);
  const [probing, setProbing] = useState(false);

  const secretKeys = [
    ...new Set([
      ...server.env.filter((e) => e.secret).map((e) => e.key),
      ...(server.headerKeys ?? []).map((h) => (h.source ? h.key : (h.env ?? h.key))),
    ]),
  ];
  const [references, setReferences] = useState<Record<string, string | undefined>>({});
  useEffect(() => {
    // eslint-disable-next-line react-hooks/set-state-in-effect -- Reset editable references when the server definition changes.
    setReferences(
      Object.fromEntries(
        [...server.env, ...(server.headerKeys ?? [])]
          .filter((e) => e.source)
          .map((e) => [e.key, e.source!.ref]),
      ),
    );
  }, [server]);
  async function saveReference(key: string) {
    setBusyKey(key);
    try {
      const registry = await setSecretReference(server.id, key, references[key]!);
      onSaved(registry);
      onChanged?.();
      toast.success(t("Reference saved"));
    } catch (error) {
      toastError(t("Could not save reference"), { description: String(error) });
    } finally {
      setBusyKey(null);
    }
  }
  // A server with a command is stdio (matches how the backend connects); only a
  // command-less, URL-based server is remote. Guards against a stray empty-string
  // url making a stdio server show the remote token/OAuth UI.
  const isRemote = !server.command;
  const primaryKey = secretKeys[0];
  const keyHint = primaryKey ? KEY_HINTS[primaryKey] : undefined;

  // Bumped each open so a slow status fetch from a previous open can't apply
  // after a newer one (or after the dialog closed).
  const runIdRef = useRef(0);

  // Bumped each open AND before each mutation. The vault probes (secret_status,
  // has_auth_token, has_client_secret) used to block the whole window while they
  // ran, so nothing could be saved or cleared mid-probe. They no longer do, and
  // on a locked or slow keyring they take seconds - long enough for the user to
  // Save or Remove first, and have the probe's older answer then land on top of
  // the badge the mutation just set.
  //
  // Deliberately separate from `runIdRef`: only the vault-presence answers are
  // superseded by a mutation. `probeAuth` describes the server's own auth
  // requirements, is unrelated to what is vaulted, and owns the `probing`
  // spinner - retiring it here would strand that spinner on "Checking what this
  // server needs..." until the dialog was reopened.
  const vaultRunIdRef = useRef(0);

  function retireInFlightVaultProbes() {
    vaultRunIdRef.current += 1;
  }

  async function refreshStatus() {
    const runId = ++runIdRef.current;
    const vaultRunId = ++vaultRunIdRef.current;
    const fresh = () => runId === runIdRef.current;
    const vaultFresh = () => vaultRunId === vaultRunIdRef.current;
    if (secretKeys.length > 0) {
      await probeVaultedKeys(vaultRunId);
    } else {
      setVaulted({});
      setSecretProbeError(false);
    }
    if (isRemote && server.url) {
      hasAuthToken(server.id)
        .then((v) => {
          if (!vaultFresh()) return;
          setAuthSet(v);
          setAuthProbeError(false);
        })
        .catch(() => {
          // Unknown ≠ absent (SBS-789): drop any stale badge and say the check
          // failed rather than asserting either presence or absence.
          if (!vaultFresh()) return;
          setAuthSet(false);
          setAuthProbeError(true);
        });
      // Seed the headless form from the registry. The secret is deliberately not
      // fetched: only whether one exists, so it can never be read back out.
      const cc = server.clientCredentials ?? null;
      setCcClientId(cc?.clientId ?? "");
      setCcScope(cc?.scope ?? "");
      setCcMethod(cc?.tokenEndpointAuthMethod ?? "");
      setCcSecret("");
      setCcOpen(cc != null);
      setCcSecretSet(false);
      setCcSecretKnown(false);
      setCcSecretProbeError(false);
      hasClientSecret(server.id)
        .then((v) => {
          if (!vaultFresh()) return;
          setCcSecretSet(v);
          setCcSecretKnown(true);
          setCcSecretProbeError(false);
        })
        .catch(() => {
          if (!vaultFresh()) return;
          setCcSecretSet(false);
          setCcSecretKnown(false);
          setCcSecretProbeError(true);
        });
      setProbing(true);
      setAuthInfo(null);
      probeAuth(server.url)
        .then((v) => fresh() && setAuthInfo(v))
        .catch(() => {})
        .finally(() => fresh() && setProbing(false));
    }
  }

  /** Ask which env keys are vaulted, under an already-claimed vault generation.
   * `secret_status` is all-or-nothing: it errs if any key read fails, so there
   * is one answer for the whole list and one warning to show. */
  async function probeVaultedKeys(vaultRunId: number) {
    try {
      const pairs = await secretStatus(
        server.id,
        secretKeys.filter(
          (key) =>
            ![...server.env, ...(server.headerKeys ?? [])].find((e) => e.key === key)
              ?.source,
        ),
      );
      if (vaultRunId !== vaultRunIdRef.current) return;
      setVaulted(Object.fromEntries(pairs));
      setSecretProbeError(false);
    } catch {
      // Unknown ≠ absent (SBS-841). The backend errs on a failed vault read
      // rather than reporting the key unvaulted; swallowing that here would put
      // the same lie back on screen - no badge, a first-time paste prompt, no
      // Remove button - so drop any stale badge and say the check failed.
      if (vaultRunId !== vaultRunIdRef.current) return;
      setVaulted({});
      setSecretProbeError(true);
    }
  }

  /** Re-run the env-key probe once the keychain is unlocked. Deliberately not
   * cleared by a successful `save`: writing one key says nothing about the
   * others, and only a clean read makes the list authoritative again. */
  async function retryVaultedKeysProbe() {
    // A vault probe, so it rides the vault generation: a mutation started while
    // this retry is in flight must win.
    const vaultRunId = ++vaultRunIdRef.current;
    setSecretProbeError(false);
    await probeVaultedKeys(vaultRunId);
  }

  async function retrySecretProbe() {
    // A vault probe, so it rides the vault generation: a mutation started while
    // this retry is in flight must win.
    const vaultRunId = ++vaultRunIdRef.current;
    setCcSecretKnown(false);
    setCcSecretProbeError(false);
    try {
      const present = await hasClientSecret(server.id);
      if (vaultRunId !== vaultRunIdRef.current) return;
      setCcSecretSet(present);
      setCcSecretKnown(true);
    } catch {
      if (vaultRunId !== vaultRunIdRef.current) return;
      setCcSecretSet(false);
      setCcSecretKnown(false);
      setCcSecretProbeError(true);
    }
  }

  function onOpenChange(next: boolean) {
    setOpen(next);
    if (next) refreshStatus();
    else {
      runIdRef.current += 1;
      vaultRunIdRef.current += 1;
      void cancelOauth();
      onClose?.();
    }
  }
  // Opened from a menu: load the stored state once, as a trigger click would.
  const autoOpened = useRef(false);
  useEffect(() => {
    if (!autoOpen || autoOpened.current) return;
    autoOpened.current = true;
    refreshStatus();
    // eslint-disable-next-line react-hooks/exhaustive-deps -- once, on mount
  }, []);

  async function saveAuth() {
    if (!authInput) return;
    retireInFlightVaultProbes();
    setBusyKey("auth");
    try {
      await setAuthToken(server.id, authInput);
      setAuthSet(true);
      // A successful write is an authoritative "token present" — clear any
      // earlier failed-probe warning.
      setAuthProbeError(false);
      setAuthInput("");
      toast.success(t("Saved auth token"));
      focusAfterAction(() => tokenInputRef.current);
      onChanged?.();
    } catch (e) {
      toastError(secretErrorMessage(e));
    } finally {
      setBusyKey(null);
    }
  }

  async function clearAuth() {
    retireInFlightVaultProbes();
    setBusyKey("auth-clear");
    try {
      await clearAuthToken(server.id);
      setAuthSet(false);
      toast.success(t("Cleared auth token"));
      focusAfterAction(() => tokenInputRef.current);
      onChanged?.();
    } catch (e) {
      toastError(secretErrorMessage(e));
      // A partial failure (keychain removed, gateway reload failed) must not leave
      // the green "vaulted" badge up: re-probe the authoritative keychain state so
      // the badge reflects what the backend actually holds (#743).
      void refreshStatus();
    } finally {
      setBusyKey(null);
    }
  }

  async function saveClientCredentials() {
    if (!ccClientId.trim()) {
      toastError(t("Enter the client id issued by your authorization server."));
      return;
    }
    // A blank secret means "keep the stored one", which is only meaningful when
    // one exists. Catch it here so the first-time case gets a direct instruction
    // instead of a backend error describing internal state. Skipped until the
    // presence probe has settled: the backend knows authoritatively and returns a
    // clear message, so deferring is always safe, while guessing is not.
    if (ccSecretKnown && !ccSecretSet && !ccSecret.trim()) {
      toastError(t("Enter the client secret issued by your authorization server."));
      return;
    }
    retireInFlightVaultProbes();
    setCcBusy(true);
    try {
      onSaved(
        await setClientCredentials(
          server.id,
          ccClientId.trim(),
          ccSecret,
          ccMethod ? ccMethod : null,
          ccScope.trim() ? ccScope.trim() : null,
        ),
      );
      setCcSecretSet(true);
      setCcSecretKnown(true);
      setCcSecretProbeError(false);
      setCcSecret("");
      toast.success(t("Saved client credentials"), {
        description: t("The next connection will request a token. No browser needed."),
      });
      onChanged?.();
    } catch (e) {
      toastError(`${e}`);
    } finally {
      setCcBusy(false);
    }
  }

  async function removeClientCredentials() {
    retireInFlightVaultProbes();
    setCcBusy(true);
    try {
      onSaved(await clearClientCredentials(server.id));
      setCcSecretSet(false);
      setCcSecretKnown(true);
      setCcSecretProbeError(false);
      setCcClientId("");
      setCcSecret("");
      setCcScope("");
      setCcMethod("");
      setCcOpen(false);
      toast.success(t("Removed client credentials"));
      focusAfterAction(() => clientDisclosureRef.current);
      onChanged?.();
    } catch (e) {
      toastError(`${e}`);
    } finally {
      setCcBusy(false);
    }
  }

  async function cancelOauth() {
    const attempt = oauthRef.current;
    if (!attempt) return;
    attempt.retired = true;
    setOauthMessage(t("Cancelling browser sign-in…"));
    try {
      // A rejected id allocation never dispatched a worker, so there is
      // nothing in the backend to cancel.
      const id = await attempt.id.catch(() => null);
      const cancelled = id === null || (await cancelOauthAttempt(id));
      if (oauthRef.current !== attempt) return;
      oauthRef.current = null;
      setOauthBusy(false);
      setOauthMessage(
        cancelled
          ? t("Browser sign-in cancelled. Sign in with browser to try again.")
          : t(
              "Browser sign-in already finished. Check the token status before trying again.",
            ),
      );
      if (!cancelled) void refreshStatus();
    } catch (e) {
      // Keep the attempt available for another cancellation request.
      if (oauthRef.current === attempt) {
        setOauthMessage(t("Could not cancel sign-in. Try Cancel sign-in again."));
        toastError(`${e}`);
      }
    }
  }

  async function doOauth() {
    if (!server.url || oauthRef.current) return;
    retireInFlightVaultProbes();
    const attempt = { id: startOauthAttempt(), retired: false };
    oauthRef.current = attempt;
    const fresh = () => oauthRef.current === attempt && !attempt.retired;
    setOauthBusy(true);
    setOauthMessage("");
    try {
      const id = await attempt.id;
      if (!fresh()) {
        await cancelOauthAttempt(id);
        return;
      }
      await authenticateOauth(server.id, server.url, id);
      if (!fresh()) return;
      setAuthSet(true);
      setAuthProbeError(false);
      setOauthMessage(
        t("Browser sign-in completed. Your token is stored in the keychain."),
      );
      toast.success(t("Authenticated"));
      onChanged?.();
    } catch (e) {
      if (!fresh()) return;
      // Invocation can fail after allocating an id but before the worker
      // dispatches. Retire that id before enabling another attempt.
      const id = await attempt.id.catch(() => null);
      if (id !== null) {
        try {
          await cancelOauthAttempt(id);
        } catch (cancelError) {
          if (!fresh()) return;
          attempt.retired = true;
          setOauthMessage(t("Could not cancel sign-in. Try Cancel sign-in again."));
          toastError(`${cancelError}`);
          return;
        }
      }
      if (!fresh()) return;
      const msg = `${e}`;
      setOauthMessage(msg);
      toastError(msg);
    } finally {
      if (fresh()) {
        oauthRef.current = null;
        setOauthBusy(false);
      }
    }
  }

  async function save(key: string, value: string) {
    if (!value) return;
    retireInFlightVaultProbes();
    setBusyKey(key);
    try {
      onSaved(await setSecret(server.id, key, value));
      setVaulted((v) => ({ ...v, [key]: true }));
      setInputs((i) => ({ ...i, [key]: "" }));
      toast.success(t("Saved {value1}", { value1: key }));
      onChanged?.();
    } catch (e) {
      toastError(secretErrorMessage(e));
    } finally {
      setBusyKey(null);
    }
  }

  // Secret command arguments are vaulted like keys but are not environment
  // variables, so they save through the launch-input path.
  const launchSecrets = (server.launch?.inputs ?? []).filter((input) => input.secret);
  async function saveLaunch(key: string) {
    const value = inputs[`launch:${key}`] ?? "";
    if (!value) return;
    setBusyKey(`launch:${key}`);
    try {
      onSaved(await setLaunchSecret(server.id, key, value));
      setInputs((i) => ({ ...i, [`launch:${key}`]: "" }));
      toast.success(translate("Saved {input}", { input: inputDisplayName(server, key) }));
      onChanged?.();
    } catch (e) {
      toastError(secretErrorMessage(e));
    } finally {
      setBusyKey(null);
    }
  }

  async function remove(key: string) {
    retireInFlightVaultProbes();
    setBusyKey(`remove:${key}`);
    try {
      onSaved(await deleteSecret(server.id, key));
      setVaulted((v) => ({ ...v, [key]: false }));
      toast.success(t("Removed {value1}", { value1: key }));
      onChanged?.();
    } catch (e) {
      toastError(secretErrorMessage(e));
    } finally {
      setBusyKey(null);
    }
  }

  async function addNew() {
    const k = newKey.trim();
    if (!k || !(newReference ?? newValue)) return;
    retireInFlightVaultProbes();
    setBusyKey("add");
    try {
      onSaved(
        newReference !== undefined
          ? await setSecretReference(server.id, k, newReference)
          : await setSecret(server.id, k, newValue),
      );
      if (newReference === undefined) setVaulted((v) => ({ ...v, [k]: true }));
      setInputs((i) => ({ ...i, [k]: "" }));
      toast.success(t("Saved {value1}", { value1: k }));
      onChanged?.();
      setNewKey("");
      setNewValue("");
      setNewReference(undefined);
    } catch (e) {
      toastError(secretErrorMessage(e));
    } finally {
      setBusyKey(null);
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      {/* Opened from a menu, it has no trigger of its own. */}
      {!(autoOpen && !trigger) && (
        <DialogTrigger asChild>
          {trigger ?? (
            <button
              aria-label={t("Manage secrets for {value1}", { value1: server.name })}
              className="rounded p-1 text-muted-foreground transition hover:bg-accent hover:text-foreground"
            >
              <KeyRound className="size-3.5" />
            </button>
          )}
        </DialogTrigger>
      )}
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>
            <Trans message={"Secrets for {value1}"} values={{ value1: server.name }} />
          </DialogTitle>
        </DialogHeader>

        <div className="flex flex-col gap-3 py-1">
          {isRemote && server.url && (
            <div className="flex flex-col gap-2.5 border-b pb-3">
              {probing && (
                <p className="text-meta text-muted-foreground">
                  {t("Checking what this server needs… ")}
                </p>
              )}

              {authInfo?.kind === "none" ? (
                <div className="flex items-start gap-2 rounded-md bg-success/10 p-2.5 text-meta text-success">
                  <Check className="mt-0.5 size-3.5 shrink-0" />
                  <span>
                    {t(
                      "This server connects without auth. Just enable it, no token needed. ",
                    )}
                  </span>
                </div>
              ) : (
                <>
                  {authInfo?.vendor && authInfo.instructions && (
                    <div className="rounded-md bg-muted/40 p-2.5 text-meta text-muted-foreground">
                      <span className="font-medium text-foreground">
                        {authInfo.vendor}:{" "}
                      </span>
                      {authInfo.instructions}
                      {authInfo.tokenUrl && (
                        <button
                          onClick={() => openExternal(authInfo.tokenUrl)}
                          className="ml-1 inline-flex items-center gap-0.5 text-owned hover:underline"
                        >
                          <Trans
                            message={"get a token {value1}"}
                            values={{ value1: <ExternalLink className="size-3" /> }}
                          />
                        </button>
                      )}
                    </div>
                  )}

                  {authInfo?.kind === "oauth" && (
                    <p className="text-meta text-muted-foreground">
                      {t(
                        "This server supports browser sign-in. A pasted access token is optional if your provider supplies one. ",
                      )}
                    </p>
                  )}
                  {oauthMessage && (
                    <p role="status" className="text-meta text-muted-foreground">
                      {oauthMessage}
                    </p>
                  )}
                  <div className="flex flex-col gap-1.5">
                    <div className="flex items-center gap-2">
                      <Label className="text-meta">{t("Access token")}</Label>
                      {authSet && (
                        <span className="inline-flex items-center gap-1 text-meta text-success">
                          <Trans
                            message={"{value1}vaulted"}
                            values={{ value1: <Check className="size-3" /> }}
                          />
                        </span>
                      )}
                      {authProbeError && (
                        <span className="text-meta text-warning">
                          {t("couldn't check the keychain ")}
                        </span>
                      )}
                    </div>
                    <div className="flex items-center gap-2">
                      <Input
                        ref={tokenInputRef}
                        type="password"
                        placeholder={
                          authSet ? t("•••••••• (set)") : t("paste access token")
                        }
                        value={authInput}
                        onChange={(e) => setAuthInput(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === "Enter") saveAuth();
                        }}
                      />
                      <Button
                        size="sm"
                        variant="outline"
                        disabled={oauthBusy || busyKey !== null || !authInput}
                        onClick={saveAuth}
                      >
                        {busyKey === "auth" ? (
                          <>
                            <Loader2 className="size-4 animate-spin" />
                            {t("Saving… ")}
                          </>
                        ) : (
                          t("Save")
                        )}
                      </Button>
                      {authSet && (
                        <ConfirmDialog
                          destructive
                          title={t("Remove this credential?")}
                          description={t(
                            "The saved credential is deleted from your keychain. You'll need to authenticate this server again before it works.",
                          )}
                          confirmLabel={t("Remove")}
                          onConfirm={clearAuth}
                          trigger={
                            <Button
                              size="icon"
                              variant="ghost"
                              className="size-8 shrink-0 text-muted-foreground hover:text-destructive"
                              aria-label={t("Clear auth token")}
                              disabled={oauthBusy || busyKey !== null}
                            >
                              {busyKey === "auth-clear" ? (
                                <Loader2 className="size-4 animate-spin" />
                              ) : (
                                <Trash2 className="size-4" />
                              )}
                            </Button>
                          }
                        />
                      )}
                    </div>
                  </div>

                  {(authInfo == null ||
                    authInfo.kind === "oauth" ||
                    authInfo.kind === "unknown") && (
                    <>
                      <Button
                        variant="secondary"
                        size="sm"
                        disabled={oauthBusy}
                        onClick={doOauth}
                      >
                        {oauthBusy ? (
                          <>
                            <Loader2 className="size-4 animate-spin" />
                            {t("Waiting for browser sign-in… ")}
                          </>
                        ) : (
                          t("Sign in with browser")
                        )}
                      </Button>
                      {oauthBusy && (
                        <Button variant="outline" size="sm" onClick={cancelOauth}>
                          {t("Cancel sign-in ")}
                        </Button>
                      )}
                      {!oauthBusy && /mac/i.test(navigator.userAgent) && (
                        <p className="text-meta text-muted-foreground">
                          {t(
                            "On macOS, set Chrome or Brave as your default browser first. Safari can block the local sign-in redirect. ",
                          )}
                        </p>
                      )}
                      {oauthBusy && (
                        <p className="text-meta text-muted-foreground">
                          {t(
                            "Finish signing in and approve access in your browser. This attempt waits up to 3 minutes for the browser callback. If you closed the browser, cancel sign-in, then sign in again to reopen it. Closing this panel cancels sign-in. Closing the app window keeps Toolport running in the tray; use Quit Toolport to exit. ",
                          )}
                        </p>
                      )}
                    </>
                  )}

                  {authInfo?.kind === "token" && (
                    <p className="text-meta text-muted-foreground">
                      {t(
                        "This server needs a pasted token. OAuth sign-in isn't available here. ",
                      )}
                    </p>
                  )}

                  {/* Headless auth. Kept behind a disclosure so the common case
                      (browser sign-in) stays the obvious one, and deliberately
                      worded to distinguish the two: the failure people hit is
                      configuring this and then waiting for a browser prompt that
                      never comes. */}
                  <div className="mt-1 border-t border-border/60 pt-3">
                    {!ccOpen ? (
                      <button
                        ref={clientDisclosureRef}
                        type="button"
                        className="text-meta text-muted-foreground underline underline-offset-2 hover:text-foreground"
                        onClick={() => setCcOpen(true)}
                      >
                        {t("No browser available? Use a client id and secret instead ")}
                      </button>
                    ) : (
                      <div className="space-y-2">
                        <div className="flex items-center justify-between gap-2">
                          <p className="text-meta font-medium">
                            {t("Client credentials (no browser) ")}
                          </p>
                          {ccSecretSet && (
                            <span className="inline-flex items-center gap-1 text-meta text-muted-foreground">
                              <Trans
                                message={"{value1} secret stored"}
                                values={{ value1: <Check className="size-3" /> }}
                              />
                            </span>
                          )}
                          {ccSecretProbeError && (
                            <span className="text-meta text-warning">
                              {t("Couldn't check the stored secret ")}
                            </span>
                          )}
                        </div>
                        <p className="text-meta text-muted-foreground">
                          {t(
                            "For servers that authenticate the application rather than a person, e.g. on a build machine. Toolport requests a token directly and renews it automatically; it never opens a browser for this server. ",
                          )}
                        </p>
                        <Input
                          value={ccClientId}
                          onChange={(e) => setCcClientId(e.target.value)}
                          placeholder={t("Client ID")}
                          autoComplete="off"
                        />
                        <Input
                          type="password"
                          value={ccSecret}
                          onChange={(e) => setCcSecret(e.target.value)}
                          placeholder={
                            ccSecretSet
                              ? t("Client secret (leave blank to keep the stored one)")
                              : t("Client secret")
                          }
                          autoComplete="off"
                        />
                        <Input
                          value={ccScope}
                          onChange={(e) => setCcScope(e.target.value)}
                          placeholder={t("Scopes (optional, space separated)")}
                          autoComplete="off"
                        />
                        <p className="text-meta text-muted-foreground">
                          <Trans
                            message={
                              "The secret is stored in your OS keychain, never in Toolport’s config file, backups, or shared setups. {value1}{value2}"
                            }
                            values={{
                              value1: ccSecretSet
                                ? t(
                                    " It cannot be shown again; leave the field blank to keep it.",
                                  )
                                : "",
                              value2: ccSecretProbeError
                                ? t(
                                    " Toolport couldn't check whether one is already stored, so it will not assume the field is empty. Retry or save and let the backend decide.",
                                  )
                                : "",
                            }}
                          />
                        </p>
                        {ccSecretProbeError && (
                          <button
                            type="button"
                            className="text-meta font-medium text-primary hover:underline"
                            onClick={() => void retrySecretProbe()}
                          >
                            {t("Retry the secret check ")}
                          </button>
                        )}
                        <div className="flex gap-2">
                          <Button
                            size="sm"
                            disabled={oauthBusy || ccBusy}
                            onClick={saveClientCredentials}
                            aria-label={t("Save client credentials")}
                          >
                            {ccBusy ? (
                              <Loader2 className="size-4 animate-spin" />
                            ) : (
                              t("Save")
                            )}
                          </Button>
                          {(ccSecretSet || server.clientCredentials) && (
                            <ConfirmDialog
                              destructive
                              title={t("Remove client credentials?")}
                              description={t(
                                "The client secret is deleted from your keychain and cannot be shown again. You'll need to get a new one from your authorization server to reconnect this way.",
                              )}
                              confirmLabel={t("Remove")}
                              onConfirm={removeClientCredentials}
                              trigger={
                                <Button
                                  size="sm"
                                  variant="ghost"
                                  disabled={oauthBusy || ccBusy}
                                  aria-label={t("Remove client credentials")}
                                >
                                  {t("Remove ")}
                                </Button>
                              }
                            />
                          )}
                        </div>
                      </div>
                    )}
                  </div>
                </>
              )}
            </div>
          )}

          {/* Key-based servers: the API key entry is the primary, obvious action. */}
          {secretKeys.length > 0 && (
            <div className="flex flex-col gap-3">
              {keyHint && (
                <div className="rounded-md bg-muted/40 p-2.5 text-meta text-muted-foreground">
                  <span className="font-medium text-foreground">
                    {vendorFromKey(primaryKey)}:{" "}
                  </span>
                  {t(keyHint.hint)}
                  {keyHint.url && (
                    <button
                      onClick={() => openExternal(keyHint.url)}
                      className="ml-1 inline-flex items-center gap-0.5 text-owned hover:underline"
                    >
                      <Trans
                        message={"get your key {value1}"}
                        values={{ value1: <ExternalLink className="size-3" /> }}
                      />
                    </button>
                  )}
                </div>
              )}

              {/* Without this the failed probe is invisible: every badge and
                  Remove button is simply missing, which reads as "nothing is
                  saved here" (SBS-841). */}
              {secretProbeError && (
                <div className="toolport-alert border-warning bg-warning/8 p-2.5 text-meta text-warning">
                  <p>
                    {t(
                      "Couldn't check the keychain, so saved keys aren't shown below. Unlock it and retry; saving now overwrites anything already stored. ",
                    )}
                  </p>
                  <button
                    type="button"
                    className="mt-1 font-medium underline underline-offset-2"
                    onClick={() => void retryVaultedKeysProbe()}
                  >
                    {t("Retry the keychain check ")}
                  </button>
                </div>
              )}

              {secretKeys.map((key) => (
                <div key={key} className="flex flex-col gap-1.5">
                  <div className="flex items-center gap-2">
                    <Label className="text-sm font-medium">
                      <Trans
                        message={"{value1} API key"}
                        values={{ value1: vendorFromKey(key) }}
                      />
                    </Label>
                    <code className="rounded bg-muted px-1 py-0.5 font-mono text-xs text-muted-foreground">
                      {key}
                    </code>
                    {vaulted[key] && (
                      <span className="inline-flex items-center gap-1 text-meta text-success">
                        <Trans
                          message={"{value1}saved"}
                          values={{ value1: <Check className="size-3" /> }}
                        />
                      </span>
                    )}
                  </div>
                  <select
                    aria-label={t("Key source for {value1}", { value1: key })}
                    className="self-start rounded border bg-background p-1 text-xs"
                    value={references[key] !== undefined ? "reference" : "paste"}
                    onChange={(e) =>
                      setReferences((refs) => ({
                        ...refs,
                        [key]: e.target.value === "reference" ? "op://" : undefined,
                      }))
                    }
                  >
                    <option value="paste">{t("Paste a key")}</option>
                    <option value="reference">{t("From a password manager")}</option>
                  </select>
                  {references[key] !== undefined ? (
                    <>
                      <p className="text-meta">
                        {referenceProvider(references[key])?.name ??
                          t("Password manager")}
                      </p>
                      <SecretReferenceField
                        serverId={server.id}
                        value={references[key]!}
                        onChange={(ref) =>
                          setReferences((refs) => ({ ...refs, [key]: ref }))
                        }
                      />
                      <Button
                        size="sm"
                        className="self-start"
                        disabled={busyKey !== null || !references[key]}
                        onClick={() => void saveReference(key)}
                      >
                        {t("Save reference")}
                      </Button>
                    </>
                  ) : (
                    <div className="flex items-center gap-2">
                      <Input
                        type="password"
                        placeholder={
                          vaulted[key]
                            ? t("•••••••• (saved)")
                            : t("paste your {value1} API key", {
                                value1: vendorFromKey(key),
                              })
                        }
                        value={inputs[key] ?? ""}
                        onChange={(e) =>
                          setInputs((i) => ({ ...i, [key]: e.target.value }))
                        }
                        onKeyDown={(e) => {
                          if (e.key === "Enter") save(key, inputs[key] ?? "");
                        }}
                      />
                      <Button
                        size="sm"
                        disabled={busyKey !== null || !(inputs[key] ?? "")}
                        onClick={() => save(key, inputs[key] ?? "")}
                      >
                        {busyKey === key ? (
                          <>
                            <Loader2 className="size-4 animate-spin" />
                            {t("Saving…")}
                          </>
                        ) : (
                          t("Save")
                        )}
                      </Button>
                      {vaulted[key] && (
                        <ConfirmDialog
                          destructive
                          title={t("Remove the {value1} API key?", {
                            value1: vendorFromKey(key),
                          })}
                          description={t(
                            "The saved key is deleted from your keychain. You'll need to paste it again before this server works.",
                          )}
                          confirmLabel={t("Remove")}
                          onConfirm={() => remove(key)}
                          trigger={
                            <Button
                              size="icon"
                              variant="ghost"
                              className="size-8 shrink-0 text-muted-foreground hover:text-destructive"
                              aria-label={t("Remove {value1}", { value1: key })}
                              disabled={busyKey !== null}
                            >
                              {busyKey === `remove:${key}` ? (
                                <Loader2 className="size-4 animate-spin" />
                              ) : (
                                <Trash2 className="size-4" />
                              )}
                            </Button>
                          }
                        />
                      )}
                    </div>
                  )}
                </div>
              ))}
            </div>
          )}

          {launchSecrets.map((input) => (
            <div key={input.key} className="flex flex-col gap-1.5">
              <Label className="text-sm font-medium">
                {inputDisplayName(server, input.key)}
              </Label>
              <div className="flex items-center gap-2">
                <Input
                  type="password"
                  aria-label={inputDisplayName(server, input.key)}
                  placeholder={t("Enter the value for this machine")}
                  value={inputs[`launch:${input.key}`] ?? ""}
                  onChange={(e) =>
                    setInputs((i) => ({ ...i, [`launch:${input.key}`]: e.target.value }))
                  }
                  onKeyDown={(e) => {
                    if (e.key === "Enter") void saveLaunch(input.key);
                  }}
                />
                <Button
                  size="sm"
                  disabled={busyKey !== null || !(inputs[`launch:${input.key}`] ?? "")}
                  onClick={() => void saveLaunch(input.key)}
                >
                  {busyKey === `launch:${input.key}` ? t("Saving…") : t("Save")}
                </Button>
              </div>
            </div>
          ))}

          {secretKeys.length === 0 && launchSecrets.length === 0 && !isRemote && (
            <p className="text-sm text-muted-foreground">
              {t(
                "This server didn't declare an API key. If it needs one, add it as an environment variable below. ",
              )}
            </p>
          )}

          {/* Extra env secrets are an advanced case; collapse them unless they're
              the only option (a stdio server that declared no keys). */}
          {!isRemote && (
            <details
              className="mt-1 border-t pt-3"
              open={secretKeys.length === 0 && !isRemote}
            >
              <summary className="cursor-pointer text-meta text-muted-foreground select-none">
                {t("Add another environment secret ")}
              </summary>
              <div className="mt-2 flex flex-col gap-2">
                <Input
                  placeholder={t("ENV_NAME")}
                  className="font-mono"
                  value={newKey}
                  onChange={(e) => setNewKey(e.target.value)}
                />
                <select
                  aria-label={t("Key source for new variable")}
                  className="self-start rounded border bg-background p-1 text-xs"
                  value={newReference === undefined ? "paste" : "reference"}
                  onChange={(e) =>
                    setNewReference(e.target.value === "reference" ? "op://" : undefined)
                  }
                >
                  <option value="paste">{t("Paste a key")}</option>
                  <option value="reference">{t("From a password manager")}</option>
                </select>
                {newReference !== undefined ? (
                  <SecretReferenceField
                    serverId={server.id}
                    value={newReference}
                    onChange={setNewReference}
                  />
                ) : (
                  <Input
                    type="password"
                    placeholder={t("value")}
                    value={newValue}
                    onChange={(e) => setNewValue(e.target.value)}
                  />
                )}
                <Button
                  size="icon"
                  className="size-8 shrink-0"
                  aria-label={t("Add secret")}
                  disabled={
                    busyKey !== null || !newKey.trim() || !(newReference ?? newValue)
                  }
                  onClick={addNew}
                >
                  {busyKey === "add" ? (
                    <Loader2 className="size-4 animate-spin" />
                  ) : (
                    <Plus className="size-4" />
                  )}
                </Button>
              </div>
            </details>
          )}
        </div>
      </DialogContent>
    </Dialog>
  );
}
