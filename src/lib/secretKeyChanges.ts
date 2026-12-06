import { msg, type SourceMessage } from "./i18n";

export const KEEP_IN_KEYCHAIN = msg("Enter a value, or leave it in the keychain.");
const NAME_THIS_VARIABLE = msg("Give this variable a name, or remove it.");
const NAME_USED_BY_ARGUMENT = msg(
  "This name is already used by a secret argument. Choose another name.",
);

interface EditorRow {
  storedAs?: string;
  key: string;
  value: string;
  secret?: boolean;
}

export interface EditorSnapshot {
  secretsGeneration?: number;
  /** Original and current names for credential rows still in the dialog. */
  storedRows: [string, string][];
  retryReferenceApproval?: boolean;
}

export function editorSnapshot(
  secretsGeneration: number | undefined,
  rows: EditorRow[],
): EditorSnapshot {
  return {
    secretsGeneration,
    storedRows: rows.flatMap((row) =>
      row.storedAs === undefined ? [] : [[row.storedAs, row.key.trim()]],
    ),
  };
}

export function secretRowProblem(
  row: EditorRow,
  launchKeys: string[],
): SourceMessage | null {
  const name = row.key.trim();
  if (row.storedAs !== undefined) {
    if (!name) return NAME_THIS_VARIABLE;
    if (row.secret === false && !row.value.trim()) return KEEP_IN_KEYCHAIN;
  }
  return launchKeys.includes(name) ? NAME_USED_BY_ARGUMENT : null;
}
