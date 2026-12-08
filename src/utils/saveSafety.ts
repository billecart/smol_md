export function isUnsafeEmptyOverwrite(
  markdown: string,
  originalMarkdown: string,
  filePath: string | null,
) {
  return Boolean(filePath) && markdown.length === 0 && originalMarkdown.length > 0;
}

// Must match SAVE_BLOCKED in src-tauri/src/lib.rs.
export const SAVE_BLOCKED_MESSAGE = "smol_md isn't allowed to save in this folder.";

export function isSaveBlockedError(message: string) {
  return message === SAVE_BLOCKED_MESSAGE;
}
