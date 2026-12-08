import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { confirm, save } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { listen } from "@tauri-apps/api/event";
import { FindBar } from "./components/FindBar";
import { Notice, type NoticeMessage } from "./components/Notice";
import {
  RichEditor,
  type FormatCommandId,
  type RichEditorHandle,
  setRichEditorPreferences,
} from "./components/RichEditor";
import {
  loadEditorPreferences,
  saveEditorPreferences,
  type EditorPreferences,
} from "./utils/editorPreferences";
import { transformText, type TextTransform } from "./utils/textTransforms";
import { SourceEditor } from "./components/SourceEditor";
import { useScrollMemory } from "./hooks/useScrollMemory";
import { StatusBar } from "./components/StatusBar";
import { TopTabs } from "./components/TopTabs";
import { UpdateNotice } from "./components/UpdateNotice";
import { Toolbar } from "./components/Toolbar";
import { useBeforeCloseWarning } from "./hooks/useBeforeCloseWarning";
import { useDocumentState } from "./hooks/useDocumentState";
import type { OpenDocument } from "./hooks/useDocumentState";
import { useInPageFind } from "./hooks/useInPageFind";
import { useKeyboardShortcuts } from "./hooks/useKeyboardShortcuts";
import {
  forceQuit,
  isRunningInTauri,
  listenForOpenedMarkdownFiles,
  openMarkdownFile,
  openMarkdownFileAtPath,
  readMarkdownFileOnDisk,
  openStartupMarkdownFile,
  exportPdf,
  getFileName,
  printDocument,
  setRecentDocuments as setNativeRecentDocuments,
  setUnsavedChanges,
  takeOpenedMarkdownFiles,
  saveMarkdownFile,
  saveMarkdownFileAs,
  ensureMarkdownExtension,
  type OpenedMarkdownFile,
  type OpenedMarkdownFilesResult,
  openExternalUrl,
  setEditMenuChecks,
} from "./services/fileService";
import { checkForUpdate } from "./services/updateService";
import { isMacOs } from "./utils/platform";
import {
  addRecentDocument,
  removeRecentDocument,
  loadRecentDocuments,
  saveRecentDocuments,
  type RecentDocument,
} from "./utils/recentDocuments";
import { applyPendingMarkdown, isSameFileText, toFileText } from "./utils/documentModel";
import { getDirectory, pickDefaultDirectory } from "./utils/filePaths";
import { inlineLocalImages, prepareImagesForSave } from "./services/imageService";
import { isSaveBlockedError, isUnsafeEmptyOverwrite } from "./utils/saveSafety";
import {
  LATEST_RELEASE_PAGE_URL,
  saveDismissedUpdateVersion,
} from "./utils/updateCheck";
import { zoomIn, zoomOut, zoomStyle } from "./utils/zoom";

type EditorMode = "rich" | "source";

function App() {
  const documentState = useDocumentState();
  const {
    filePath,
    fileName,
    markdown,
    originalMarkdown,
    isDirty,
    lastSavedAt,
    lineEnding,
    hasBom,
    documents,
    activeDocumentId,
    hasDirtyDocuments,
    setActiveDocumentId,
    reorderDocument,
    setMarkdown,
    loadDocument,
    loadDocuments,
    markSaved,
    createNewDocument,
    closeDocument,
    resetWorkspace,
  } = documentState;
  const [message, setMessage] = useState("Ready");
  const [notice, setNotice] = useState<NoticeMessage | null>(null);
  const noticeIdRef = useRef(0);

  // Anything that went wrong goes through here: it still reaches the status
  // bar, but also raises a notice the user does not have to go looking for.
  const reportProblem = useCallback((text: string) => {
    noticeIdRef.current += 1;
    setNotice({ id: noticeIdRef.current, text });
    setMessage(text);
  }, []);

  const dismissNotice = useCallback(() => setNotice(null), []);
  const [availableUpdate, setAvailableUpdate] = useState<string | null>(null);

  useEffect(() => {
    let isCurrent = true;

    void checkForUpdate().then((version) => {
      if (isCurrent) {
        setAvailableUpdate(version);
      }
    });

    return () => {
      isCurrent = false;
    };
  }, []);

  const dismissUpdate = useCallback(() => {
    setAvailableUpdate((version) => {
      if (version) {
        saveDismissedUpdateVersion(version);
      }
      return null;
    });
  }, []);

  const downloadUpdate = useCallback(() => {
    void openExternalUrl(LATEST_RELEASE_PAGE_URL);
    dismissUpdate();
  }, [dismissUpdate]);
  const [zoomLevel, setZoomLevel] = useState(1);
  const [editorMode, setEditorMode] = useState<EditorMode>("rich");
  const [recentDocuments, setRecentDocuments] = useState<RecentDocument[]>([]);
  const find = useInPageFind();
  const hasCheckedStartupFile = useRef(false);
  const isDesktopApp = isRunningInTauri();
  const isMacDesktopApp = isDesktopApp && isMacOs();
  const richEditorRef = useRef<RichEditorHandle>(null);
  const [editorPreferences, setEditorPreferences] =
    useState<EditorPreferences>(loadEditorPreferences);

  // Edit menu switches: the editor reads them, they're kept for next time,
  // and the native menu's checkmarks follow.
  useEffect(() => {
    setRichEditorPreferences(editorPreferences);
    saveEditorPreferences(editorPreferences);
    if (isMacDesktopApp) {
      void setEditMenuChecks(editorPreferences).catch(() => undefined);
    }
  }, [editorPreferences, isMacDesktopApp]);
  const latestDocumentsRef = useRef({ documents, activeDocumentId });
  latestDocumentsRef.current = { documents, activeDocumentId };
  useScrollMemory(activeDocumentId);

  // The rich editor reports edits 200ms after the last keystroke, so
  // `documents` can be missing the newest one. Everything that saves the text
  // or decides whether it can be thrown away goes through here first. Stable,
  // so the quit and window-close listeners can call it too.
  const flushDocuments = useCallback(() => {
    const { documents, activeDocumentId } = latestDocumentsRef.current;

    return applyPendingMarkdown(
      documents,
      activeDocumentId,
      richEditorRef.current?.flush() ?? null,
    );
  }, []);

  const hasUnsavedChanges = useCallback(
    () => flushDocuments().some((document) => document.isDirty),
    [flushDocuments],
  );

  const title = useMemo(() => {
    const dirtyMark = isDirty ? "*" : "";
    return `${dirtyMark}${fileName} - smol_md`;
  }, [fileName, isDirty]);

  useEffect(() => {
    document.title = title;
  }, [title]);

  useBeforeCloseWarning(hasUnsavedChanges);

  // Cmd+Q (and other app-level quit paths) don't go through the window's
  // onCloseRequested handler in useBeforeCloseWarning - they go through
  // Tauri's app-level exit path instead. The Rust side tracks a mirror of
  // hasDirtyDocuments so it can intercept that exit and ask us to confirm
  // via the "quit-requested" event below, the same way the window close
  // path already does.
  useEffect(() => {
    if (!isDesktopApp) {
      return;
    }

    void setUnsavedChanges(hasDirtyDocuments);
  }, [isDesktopApp, hasDirtyDocuments]);

  // The mirror above only updates once the rich editor reports an edit, up to
  // 200ms after the keystroke; Cmd+Q in that window would quit without asking.
  // Raising the flag early is safe: the quit-requested handler below checks
  // for real unsaved changes and quits straight away if there are none.
  const handleEditPending = useCallback(() => {
    if (isDesktopApp) {
      void setUnsavedChanges(true);
    }
  }, [isDesktopApp]);

  const isHandlingQuitRequestRef = useRef(false);

  useEffect(() => {
    if (!isDesktopApp) {
      return;
    }

    let isCancelled = false;
    let unlisten: (() => void) | undefined;

    listen("quit-requested", () => {
      void (async () => {
        // Guard against re-entrancy so mashing Cmd+Q can't stack multiple
        // confirmation dialogs.
        if (isHandlingQuitRequestRef.current) {
          return;
        }

        isHandlingQuitRequestRef.current = true;

        try {
          if (hasUnsavedChanges()) {
            const shouldClose = await confirm(
              "You have unsaved changes. Close without saving?",
              {
                title: "Unsaved changes",
                kind: "warning",
                okLabel: "Close without saving",
                cancelLabel: "Keep editing",
              },
            );

            if (!shouldClose) {
              return;
            }
          }

          await forceQuit();
        } finally {
          isHandlingQuitRequestRef.current = false;
        }
      })();
    })
      .then((cleanup) => {
        if (isCancelled) {
          cleanup();
          return;
        }

        unlisten = cleanup;
      })
      .catch(() => undefined);

    return () => {
      isCancelled = true;
      unlisten?.();
    };
  }, [isDesktopApp, hasUnsavedChanges]);

  useEffect(() => {
    if (isMacDesktopApp) {
      setRecentDocuments(loadRecentDocuments());
    }
  }, [isMacDesktopApp]);

  // Keeps the native macOS "Open Recent" submenu in sync with our own
  // recentDocuments state (backed by localStorage), which stays the single
  // source of truth. Runs once on mount (with whatever recentDocuments is
  // at that point) and again every time it changes.
  useEffect(() => {
    if (!isMacDesktopApp) {
      return;
    }

    void setNativeRecentDocuments(recentDocuments);
  }, [isMacDesktopApp, recentDocuments]);

  const rememberRecentDocument = useCallback(
    (opened: Pick<OpenedMarkdownFile, "filePath" | "fileName">) => {
      if (!isMacDesktopApp || !opened.filePath) {
        return;
      }

      setRecentDocuments((currentRecentDocuments) => {
        const nextRecentDocuments = addRecentDocument(currentRecentDocuments, {
          filePath: opened.filePath!,
          fileName: opened.fileName,
        });

        saveRecentDocuments(nextRecentDocuments);
        return nextRecentDocuments;
      });
    },
    [isMacDesktopApp],
  );

  useEffect(() => {
    if (!isDesktopApp || hasCheckedStartupFile.current) {
      return;
    }

    hasCheckedStartupFile.current = true;

    void openStartupMarkdownFile()
      .then((opened) => {
        if (!opened) {
          return;
        }

        loadDocument(opened);
        rememberRecentDocument(opened);
        setMessage(`Opened ${opened.fileName}`);
      })
      .catch((error) => {
        reportProblem(getErrorMessage(error));
      });
  }, [isDesktopApp, loadDocument, rememberRecentDocument]);

  // Files opened while the app is running: from Finder or the dock on macOS,
  // and on Windows a double-click in Explorer, which the single-instance
  // plugin hands to this window (src-tauri/src/lib.rs). This used to run on
  // macOS only, so on Windows those files never opened.
  useEffect(() => {
    if (!isDesktopApp) {
      return;
    }

    let isSubscribed = true;

    const openFiles = ({ files, failures }: OpenedMarkdownFilesResult) => {
      loadDocuments(files);
      files.forEach(rememberRecentDocument);

      if (failures.length > 0) {
        const names = failures.map(({ filePath }) => getFileName(filePath));
        reportProblem(
          `Could not open ${names.join(", ")}: ${getErrorMessage(failures[0]!.error)}`,
        );
      } else if (files.length === 1) {
        setMessage(`Opened ${files[0]!.fileName}`);
      } else if (files.length > 1) {
        setMessage(`Opened ${files.length} files`);
      }
    };

    let unlisten: (() => void) | undefined;

    // Order matters. Dropping a file on the dock icon of a closed app makes
    // macOS emit `opened-markdown-files` while the webview is still starting,
    // so the event can land in the gap between draining the queue and the
    // listener being ready - the file is then silently lost and the user sees
    // an empty draft instead. Registering the listener first closes that gap:
    // anything emitted beforehand is still queued on the Rust side, and
    // draining it afterwards is safe because the queue is drained, not copied.
    void (async () => {
      try {
        const listener = await listenForOpenedMarkdownFiles(
          (result) => {
            if (isSubscribed) {
              openFiles(result);
            }
          },
          (error) => {
            if (isSubscribed) {
              reportProblem(getErrorMessage(error));
            }
          },
        );

        if (!isSubscribed) {
          listener();
          return;
        }

        unlisten = listener;

        const result = await takeOpenedMarkdownFiles();

        if (isSubscribed) {
          openFiles(result);
        }
      } catch (error) {
        if (isSubscribed) {
          reportProblem(getErrorMessage(error));
        }
      }
    })();

    return () => {
      isSubscribed = false;
      unlisten?.();
    };
  }, [isDesktopApp, loadDocuments, rememberRecentDocument]);

  const confirmDiscard = async (
    targetDocument: Pick<OpenDocument, "fileName" | "isDirty"> = documentState,
  ) => {
    if (!targetDocument.isDirty) {
      return true;
    }

    if (!isDesktopApp) {
      return window.confirm(
        `${targetDocument.fileName} has unsaved changes. Do you want to discard them?`,
      );
    }

    return confirm(`${targetDocument.fileName} has unsaved changes. Discard them?`, {
      title: "Unsaved changes",
      kind: "warning",
      okLabel: "Discard changes",
      cancelLabel: "Keep editing",
    });
  };

  const handleNew = useCallback(async () => {
    createNewDocument();
    setMessage("New empty document");
  }, [createNewDocument]);

  const handleOpen = useCallback(async () => {
    try {
      // Without this the macOS panel reopens the last folder browsed, which
      // stalls for seconds when that is a cloud folder or Recents.
      const opened = await openMarkdownFile(
        pickDefaultDirectory(
          filePath,
          recentDocuments.map((document) => document.filePath),
        ),
      );

      if (!opened) {
        setMessage("Open cancelled");
        return;
      }

      loadDocument(opened);
      rememberRecentDocument(opened);
      setMessage(`Opened ${opened.fileName}`);
    } catch (error) {
      reportProblem(getErrorMessage(error));
    }
  }, [
    filePath,
    recentDocuments,
    loadDocument,
    rememberRecentDocument,
    reportProblem,
  ]);

  const handleOpenRecent = useCallback(
    async (recentDocument: RecentDocument) => {
      try {
        const opened = await openMarkdownFileAtPath(recentDocument.filePath);

        loadDocument(opened);
        rememberRecentDocument(opened);
        setMessage(`Opened ${opened.fileName}`);
      } catch (error) {
        reportProblem(getErrorMessage(error));
        setRecentDocuments((currentRecentDocuments) => {
          const nextRecentDocuments = removeRecentDocument(
            currentRecentDocuments,
            recentDocument.filePath,
          );

          saveRecentDocuments(nextRecentDocuments);
          return nextRecentDocuments;
        });
      }
    },
    [loadDocument, rememberRecentDocument],
  );

  // Genuinely depends on `markdown`, changes every keystroke, left unstable
  // on purpose (see handleSave below for the matching case).
  const handleSaveAs = useCallback(async () => {
    const latestMarkdown = richEditorRef.current?.flush() ?? markdown;
    let savedMarkdown = latestMarkdown;

    try {
      const result = await saveMarkdownFileAs(async (newPath) => {
        savedMarkdown = await prepareImagesForSave(latestMarkdown, filePath, newPath);
        return toFileText(savedMarkdown, { lineEnding, hasBom });
      }, fileName);

      if (!result) {
        setMessage("Save As cancelled");
        return;
      }

      if (savedMarkdown !== latestMarkdown) {
        setMarkdown(savedMarkdown);
      }

      markSaved(savedMarkdown, result.filePath, result.fileName);
      rememberRecentDocument({
        filePath: result.filePath,
        fileName: result.fileName,
      });
      setMessage(`Saved as ${result.fileName}`);
    } catch (error) {
      reportProblem(getErrorMessage(error));
    }
  }, [markdown, filePath, fileName, lineEnding, hasBom, setMarkdown, markSaved, rememberRecentDocument]);

  // Genuinely depends on `markdown` (and `filePath`/`originalMarkdown`,
  // which change together with it) to decide what to write and whether the
  // save is a safe overwrite - it changes every keystroke and cannot be
  // stabilized without a ref, which was explicitly out of scope for this
  // pass. (handleSaveAs is itself unstable for the same reason, so listing
  // it here doesn't lose anything.)
  const handleSave = useCallback(async () => {
    if (!filePath) {
      await handleSaveAs();
      return;
    }

    const latestMarkdown = richEditorRef.current?.flush() ?? markdown;

    try {
      if (isUnsafeEmptyOverwrite(latestMarkdown, originalMarkdown, filePath)) {
        reportProblem("Save blocked: empty content was not written over the existing file");
        return;
      }

      // Another app (Dropbox, iCloud, git, a second editor) may have changed
      // the file since it was opened or last saved here. Writing over that
      // without a word lost the other version.
      const onDisk = await readMarkdownFileOnDisk(filePath);

      if (onDisk !== null && !isSameFileText(onDisk, originalMarkdown)) {
        const replace = await confirm(
          `${fileName} was changed by another app since you opened it. Replace it with your version?`,
          {
            title: "File changed on disk",
            kind: "warning",
            okLabel: "Replace",
            cancelLabel: "Cancel",
          },
        );

        if (!replace) {
          setMessage("Save cancelled");
          return;
        }
      }

      const savedMarkdown = await prepareImagesForSave(latestMarkdown, filePath, filePath);
      await saveMarkdownFile(filePath, toFileText(savedMarkdown, { lineEnding, hasBom }));

      if (savedMarkdown !== latestMarkdown) {
        setMarkdown(savedMarkdown);
      }

      markSaved(savedMarkdown, filePath);
      setMessage("Saved");
    } catch (error) {
      const problem = getErrorMessage(error);

      if (!isSaveBlockedError(problem)) {
        reportProblem(problem);
        return;
      }

      const saveElsewhere = await confirm(
        `${problem} This happens with files opened straight from Messages. Save ${fileName} somewhere else?`,
        {
          title: "Can't save here",
          kind: "warning",
          okLabel: "Save As…",
          cancelLabel: "Cancel",
        },
      );

      if (saveElsewhere) {
        await handleSaveAs();
      } else {
        reportProblem(problem);
      }
    }
  }, [
    filePath,
    fileName,
    markdown,
    originalMarkdown,
    lineEnding,
    hasBom,
    setMarkdown,
    markSaved,
    handleSaveAs,
  ]);

  // Declared before the per-document close handlers because closing the last
  // tab falls through to closing the window.
  const handleCloseWindow = useCallback(async () => {
    if (!isDesktopApp) {
      window.close();
      return;
    }

    if (hasUnsavedChanges()) {
      const shouldClose = await confirm(
        "You have unsaved changes. Close without saving?",
        {
          title: "Unsaved changes",
          kind: "warning",
          okLabel: "Close without saving",
          cancelLabel: "Keep editing",
        },
      );

      if (!shouldClose) {
        return;
      }
    }

    await getCurrentWindow().destroy();
  }, [isDesktopApp, hasUnsavedChanges]);

  // Depends on `closeDocument`, which can't be made documents-independent
  // (see useDocumentState.ts). Left unstable on purpose rather than dropping
  // a real dependency.
  const handleCloseDocument = useCallback(
    async (documentId: string) => {
      const document = flushDocuments().find((item) => item.id === documentId);

      if (!document) {
        return;
      }

      if (!(await confirmDiscard(document))) {
        return;
      }

      closeDocument(documentId);
      setMessage(`Closed ${document.fileName}`);
    },
    [flushDocuments, closeDocument, confirmDiscard],
  );

  // Closing the last remaining tab has nowhere to go: closeDocument would
  // just swap in a fresh blank draft, so the window would appear to ignore
  // the keystroke. Close the window instead, which is what Cmd+W means on
  // macOS once the last document is gone.
  const handleCloseActiveDocument = useCallback(async () => {
    if (documents.length <= 1) {
      await handleCloseWindow();
      return;
    }

    await handleCloseDocument(activeDocumentId);
  }, [documents.length, activeDocumentId, handleCloseDocument, handleCloseWindow]);

  const handleCloseAllDocuments = useCallback(async () => {
    const dirtyDocuments = flushDocuments().filter((document) => document.isDirty);

    if (dirtyDocuments.length > 0) {
      const message =
        dirtyDocuments.length === 1
          ? `${dirtyDocuments[0]!.fileName} has unsaved changes. Discard it and close all documents?`
          : `${dirtyDocuments.length} documents have unsaved changes. Discard them and close all documents?`;

      const shouldDiscard = !isDesktopApp
        ? window.confirm(message)
        : await confirm(message, {
            title: "Unsaved changes",
            kind: "warning",
            okLabel: "close all",
            cancelLabel: "Keep editing",
          });

      if (!shouldDiscard) {
        return;
      }
    }

    resetWorkspace();
    setMessage("Closed all documents");
  }, [flushDocuments, isDesktopApp, resetWorkspace]);


  // Flushing first puts the rich editor's last edit into the same render that
  // mounts Source, so Source never starts from the text before it.
  const handleEditorModeChange = useCallback((mode: EditorMode) => {
    richEditorRef.current?.flush();
    setEditorMode(mode);
  }, []);

  const toggleEditorMode = useCallback(() => {
    richEditorRef.current?.flush();
    setEditorMode((currentMode) => (currentMode === "rich" ? "source" : "rich"));
  }, []);

  // Writes the PDF with no print panel; the only dialog is where to put it.
  const handleExportPdf = useCallback(async () => {
    try {
      const suggested = fileName.replace(/\.(md|markdown)$/i, "");
      const path = await save({
        defaultPath: `${suggested}.pdf`,
        filters: [{ name: "PDF", extensions: ["pdf"] }],
      });

      if (!path) {
        setMessage("Export cancelled");
        return;
      }

      await exportPdf(path);
      setMessage(`Exported ${path.split(/[\\/]/).pop()}`);
    } catch (error) {
      reportProblem(getErrorMessage(error));
    }
  }, [fileName, reportProblem]);

  // A copy of the document with its pictures packed inside, to send as one
  // file. The document itself, and its images folder, stay as they are.
  const handleShareSingleFile = useCallback(async () => {
    const latestMarkdown = richEditorRef.current?.flush() ?? markdown;

    try {
      const { markdown: packedMarkdown, packed, missing } = await inlineLocalImages(
        latestMarkdown,
        filePath,
      );
      const stem = fileName.replace(/\.(md|markdown)$/i, "") || "Untitled";
      const suggestedName = `${stem} (single file).md`;
      const directory = filePath ? getDirectory(filePath) : null;
      const contents = toFileText(packedMarkdown, { lineEnding, hasBom });
      let targetPath = suggestedName;

      if (isDesktopApp) {
        const chosen = await save({
          defaultPath: directory ? `${directory}/${suggestedName}` : suggestedName,
          filters: [{ name: "Markdown", extensions: ["md", "markdown"] }],
        });

        if (!chosen) {
          setMessage("Share cancelled");
          return;
        }

        targetPath = ensureMarkdownExtension(chosen);

        if (filePath && targetPath === filePath) {
          reportProblem("Choose another name: that is the document itself, which keeps its images as files.");
          return;
        }
      }

      await saveMarkdownFile(targetPath, contents);
      const savedName = targetPath.split(/[\\/]/).pop() ?? suggestedName;

      if (missing.length > 0) {
        reportProblem(
          `Saved ${savedName}, but ${missing.length} image${missing.length === 1 ? "" : "s"} could not be found and stayed as links: ${missing.join(", ")}`,
        );
      } else {
        setMessage(
          packed > 0
            ? `Saved ${savedName} with ${packed} image${packed === 1 ? "" : "s"} inside`
            : `Saved ${savedName}`,
        );
      }
    } catch (error) {
      reportProblem(getErrorMessage(error));
    }
  }, [markdown, filePath, fileName, lineEnding, hasBom, isDesktopApp, reportProblem]);

  const handleFind = useCallback(() => {
    if (find.isOpen) {
      // Refocus and select input
      const input = document.querySelector<HTMLInputElement>(".find-bar-input");
      input?.focus();
      input?.select();
      return;
    }
    find.open();
  }, [find]);

  const handleZoomIn = useCallback(() => {
    setZoomLevel((z) => zoomIn(z));
  }, []);

  const handleZoomOut = useCallback(() => {
    setZoomLevel((z) => zoomOut(z));
  }, []);

  const handleZoomReset = useCallback(() => {
    setZoomLevel(1);
  }, []);

  // Wraps around at both ends, like browser tabs.
  const selectAdjacentDocument = useCallback(
    (offset: number) => {
      if (documents.length < 2) {
        return;
      }

      const currentIndex = documents.findIndex(
        (document) => document.id === activeDocumentId,
      );
      const nextIndex =
        (currentIndex + offset + documents.length) % documents.length;
      setActiveDocumentId(documents[nextIndex]!.id);
    },
    [documents, activeDocumentId, setActiveDocumentId],
  );

  const handleNextTab = useCallback(
    () => selectAdjacentDocument(1),
    [selectAdjacentDocument],
  );

  const handlePreviousTab = useCallback(
    () => selectAdjacentDocument(-1),
    [selectAdjacentDocument],
  );

  // The ids RichEditor's context menu (and now the native Format menu) both
  // dispatch through - see FormatCommandId in RichEditor.tsx.
  const formatCommandIds = useMemo(
    () =>
      new Set<FormatCommandId>([
        "bold",
        "italic",
        "strikethrough",
        "h1",
        "h2",
        "h3",
        "bullet-list",
        "ordered-list",
        "convert-bullets",
        "blockquote",
        "code-block",
        "link",
        "highlight",
      ]),
    [],
  );

  // Edit > Spelling, Substitutions and Transformations from the native menu.
  // Spelling and substitutions work in the rich editor only: Source mode
  // shows the Markdown as it is, quotes and all.
  const handleEditMenuAction = (id: string) => {
    const toggle = (key: keyof EditorPreferences) =>
      setEditorPreferences((current) => ({ ...current, [key]: !current[key] }));

    switch (id) {
      case "spelling-while-typing":
        toggle("checkSpellingWhileTyping");
        return true;
      case "smart-quotes":
        toggle("smartQuotes");
        return true;
      case "smart-dashes":
        toggle("smartDashes");
        return true;
      case "spelling-next":
        if (editorMode !== "rich") {
          setMessage("Spelling is checked in Rich mode");
        } else if (!richEditorRef.current?.selectNextMisspelling()) {
          setMessage("No spelling mistakes found");
        }
        return true;
      case "transform-upper":
      case "transform-lower":
      case "transform-capitalize": {
        const transform = id.slice("transform-".length) as TextTransform;
        if (editorMode === "rich") {
          richEditorRef.current?.transformSelection(transform);
        } else {
          transformSourceSelection(transform);
        }
        return true;
      }
      default:
        return false;
    }
  };

  // Most of these handlers are recreated often (handleOpen/handleSave/etc.
  // depend on things that change every keystroke), so the menu-action
  // listener effect below can't list them as dependencies without
  // resubscribing constantly. Mirroring the latestDocumentsRef pattern
  // above: a ref updated after every render holds the latest closures, and
  // the listener effect itself only depends on `isDesktopApp`.
  const menuActionHandlersRef = useRef({
    handleNew,
    handleOpen,
    handleOpenRecent,
    handleCloseActiveDocument,
    handleCloseAllDocuments,
    handleSave,
    handleSaveAs,
    handleFind,
    handleExportPdf,
    handleShareSingleFile,
    toggleEditorMode,
    handleZoomIn,
    handleZoomOut,
    handleZoomReset,
    handleNextTab,
    handlePreviousTab,
    handleEditMenuAction,
    recentDocuments,
  });

  useEffect(() => {
    menuActionHandlersRef.current = {
      handleNew,
      handleOpen,
      handleOpenRecent,
      handleCloseActiveDocument,
      handleCloseAllDocuments,
      handleSave,
      handleSaveAs,
      handleFind,
      handleExportPdf,
      handleShareSingleFile,
      toggleEditorMode,
      handleZoomIn,
      handleZoomOut,
      handleZoomReset,
      handleNextTab,
      handlePreviousTab,
      handleEditMenuAction,
      recentDocuments,
    };
  });

  // Native menu items (built in src-tauri/src/lib.rs's build_app_menu) have
  // no direct way to call back into React - Rust's on_menu_event handler
  // just emits a "menu-action" event with the item's id as payload, and this
  // dispatches each id to the same handler the equivalent hamburger-menu
  // item or keyboard shortcut already uses. macOS only in practice (that's
  // the only platform with a native menu), but this listens whenever the app
  // is running as a desktop app since nothing native ever emits the event
  // otherwise.
  useEffect(() => {
    if (!isDesktopApp) {
      return;
    }

    let isCancelled = false;
    let unlisten: (() => void) | undefined;

    listen<string>("menu-action", (event) => {
      const id = event.payload;
      const handlers = menuActionHandlersRef.current;

      if (id.startsWith("recent:")) {
        const index = Number(id.slice("recent:".length));
        const recentDocument = handlers.recentDocuments[index];

        if (recentDocument) {
          void handlers.handleOpenRecent(recentDocument);
        }

        return;
      }

      if (handlers.handleEditMenuAction(id)) {
        return;
      }

      if (formatCommandIds.has(id as FormatCommandId)) {
        // No-op in Source mode: the rich editor (and its ref) isn't
        // mounted there.
        richEditorRef.current?.runFormatCommand(id as FormatCommandId);
        return;
      }

      switch (id) {
        case "new":
          void handlers.handleNew();
          break;
        case "open":
          void handlers.handleOpen();
          break;
        case "close-tab":
          void handlers.handleCloseActiveDocument();
          break;
        case "close-all":
          void handlers.handleCloseAllDocuments();
          break;
        case "save":
          void handlers.handleSave();
          break;
        case "save-as":
          void handlers.handleSaveAs();
          break;
        case "print":
          void printDocument();
          break;
        case "export-pdf":
          void handlers.handleExportPdf();
          break;
        case "share-single-file":
          void handlers.handleShareSingleFile();
          break;
        case "find":
          handlers.handleFind();
          break;
        case "toggle-mode":
          handlers.toggleEditorMode();
          break;
        case "zoom-in":
          handlers.handleZoomIn();
          break;
        case "zoom-out":
          handlers.handleZoomOut();
          break;
        case "zoom-reset":
          handlers.handleZoomReset();
          break;
        case "next-tab":
          handlers.handleNextTab();
          break;
        case "previous-tab":
          handlers.handlePreviousTab();
          break;
        default:
          break;
      }
    })
      .then((cleanup) => {
        if (isCancelled) {
          cleanup();
          return;
        }

        unlisten = cleanup;
      })
      .catch(() => undefined);

    return () => {
      isCancelled = true;
      unlisten?.();
    };
  }, [isDesktopApp, formatCommandIds]);

  // The `tabs` element passed to Toolbar is an object (a React element), so
  // it's memoized per the same rule as any other object/array prop. Note
  // this still recomputes every keystroke in practice, because `documents`
  // carries each open document's live markdown text - see the report for
  // why that's a data-model limitation this pass doesn't attempt to fix.
  const tabs = useMemo(
    () => (
      <TopTabs
        documents={documents}
        activeDocumentId={activeDocumentId}
        onSelectDocument={setActiveDocumentId}
        onCloseDocument={handleCloseDocument}
        onReorderDocument={reorderDocument}
      />
    ),
    [documents, activeDocumentId, handleCloseDocument, reorderDocument],
  );

  useKeyboardShortcuts({
    onNew: handleNew,
    onOpen: handleOpen,
    onSave: handleSave,
    onSaveAs: handleSaveAs,
    onToggleSourceMode: toggleEditorMode,
    onCloseTab: handleCloseActiveDocument,
    onCloseWindow: handleCloseWindow,
    onFind: handleFind,
    onZoomIn: handleZoomIn,
    onZoomOut: handleZoomOut,
    onZoomReset: handleZoomReset,
    onNextTab: handleNextTab,
    onPreviousTab: handlePreviousTab,
  });

  return (
    <main
      className={isMacDesktopApp ? "app-shell app-shell-macos" : "app-shell"}
    >
      {find.isOpen ? (
        <FindBar
          query={find.query}
          matchCount={find.matchCount}
          activeIndex={find.activeIndex}
          onQueryChange={find.setQuery}
          onNext={find.goNext}
          onPrev={find.goPrev}
          onClose={find.close}
        />
      ) : null}
      <Notice notice={notice} onDismiss={dismissNotice} />
      {/* A problem takes the spot first; the update waits underneath it. */}
      {notice ? null : (
        <UpdateNotice
          version={availableUpdate}
          onDownload={downloadUpdate}
          onDismiss={dismissUpdate}
        />
      )}
      <div className="top-chrome-hitbox" aria-hidden="true" />
      <div
        className={[
          "top-chrome",
          documents.length > 1 ? "top-chrome-visible" : "",
          isMacDesktopApp ? "top-chrome-macos" : "",
        ]
          .filter(Boolean)
          .join(" ")}
      >
        <Toolbar
          canSave={markdown !== originalMarkdown || Boolean(filePath)}
          editorMode={editorMode}
          tabs={tabs}
          onNew={handleNew}
          onOpen={handleOpen}
          onOpenRecent={handleOpenRecent}
          onSave={handleSave}
          onSaveAs={handleSaveAs}
          onShareSingleFile={handleShareSingleFile}
          onClose={handleCloseActiveDocument}
          onCloseAll={handleCloseAllDocuments}
          onCloseWindow={handleCloseWindow}
          onEditorModeChange={handleEditorModeChange}
          placeModeSwitchInAppBar={isMacDesktopApp}
          recentDocuments={recentDocuments}
          showOpenRecent={isMacDesktopApp}
          showBrandInAppBar={isMacDesktopApp}
          showCustomWindowControls={isDesktopApp && !isMacDesktopApp}
          showHamburgerMenu={!isMacDesktopApp}
        />
      </div>

      <section className="document-frame" aria-label="Markdown editor" style={zoomStyle(zoomLevel) as React.CSSProperties}>
        <div className="editor-column">
          {!isDesktopApp ? (
            <p className="preview-note">
              Browser preview: Save As downloads a Markdown file. The real Windows save dialog works in the desktop app.
            </p>
          ) : null}

          {editorMode === "rich" ? (
            <RichEditor
              key={activeDocumentId}
              ref={richEditorRef}
              value={markdown}
              onChange={setMarkdown}
              onEditPending={handleEditPending}
              findQuery={find.isOpen ? find.query : ""}
              findActiveIndex={find.activeIndex}
              onFindMatchCount={find.setMatchCount}
              documentPath={filePath}
              onProblem={reportProblem}
            />
          ) : (
            <SourceEditor
              key={activeDocumentId}
              value={markdown}
              onChange={setMarkdown}
              findQuery={find.isOpen ? find.query : ""}
              findActiveIndex={find.activeIndex}
              onFindMatchCount={find.setMatchCount}
            />
          )}
        </div>
      </section>

      <StatusBar
        filePath={filePath}
        isDirty={isDirty}
        lastSavedAt={lastSavedAt}
        markdown={markdown}
        message={message}
      />
    </main>
  );
}

function getErrorMessage(error: unknown) {
  if (error instanceof Error) {
    return error.message;
  }

  return String(error);
}

export default App;

// Transformations in Source mode act on the textarea's selection, or the word
// at the cursor. insertText keeps it on the textarea's own undo stack and
// reports the change like typing does.
function transformSourceSelection(transform: TextTransform) {
  const textarea = document.querySelector<HTMLTextAreaElement>(".source-editor");
  if (!textarea) return;

  let start = textarea.selectionStart;
  let end = textarea.selectionEnd;
  const text = textarea.value;
  const isWord = (character: string | undefined) =>
    character !== undefined && /[\p{L}\p{N}'’]/u.test(character);

  if (start === end) {
    while (start > 0 && isWord(text[start - 1])) start -= 1;
    while (end < text.length && isWord(text[end])) end += 1;
    if (start === end) return;
  }

  const hadSelection = textarea.selectionStart !== textarea.selectionEnd;
  const caret = textarea.selectionStart;
  const replacement = transformText(text.slice(start, end), transform, text[start - 1] ?? "");

  textarea.focus();
  textarea.setSelectionRange(start, end);
  document.execCommand("insertText", false, replacement);

  if (hadSelection) {
    textarea.setSelectionRange(start, start + replacement.length);
  } else {
    textarea.setSelectionRange(caret, caret);
  }
}
