use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{Emitter, Manager, RunEvent};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use tauri::Url;
#[cfg(target_os = "macos")]
use tauri::menu::{AboutMetadata, CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
#[cfg(target_os = "macos")]
use objc2::{define_class, msg_send, DefinedClass, MainThreadMarker, MainThreadOnly};
#[cfg(target_os = "macos")]
use objc2_app_kit::{
    NSPrintInfo, NSPrintJobSavingURL, NSPrintOperation, NSPrintSaveJob, NSSpellChecker,
};
#[cfg(target_os = "macos")]
use objc2_foundation::{
    NSCopying, NSDate, NSDefaultRunLoopMode, NSRange, NSRunLoop, NSString, NSTextCheckingType,
    NSUserDefaults, NSURL,
};
#[cfg(target_os = "macos")]
use objc2_web_kit::WKWebView;

#[derive(Default)]
struct OpenedMarkdownFiles(Mutex<Vec<String>>);

#[derive(Default)]
struct HasUnsavedChanges(AtomicBool);

// Whether a quit should be held back so the frontend can ask about unsaved
// changes. Only when a window is still there to ask in: once the last window
// is gone (the user already answered "Close without saving"), holding the quit
// would leave a windowless process behind that never exits, and every later
// Finder double-click would be sent to that process and go nowhere.
fn should_confirm_quit(app: &tauri::AppHandle) -> bool {
    let has_unsaved_changes = app
        .try_state::<HasUnsavedChanges>()
        .map(|state| state.0.load(Ordering::SeqCst))
        .unwrap_or(false);

    has_unsaved_changes && !app.webview_windows().is_empty()
}

// Holds the live "Open Recent" Submenu so `set_recent_documents` can rebuild
// its contents in place without touching the rest of the native menu. Only
// populated on macOS, where the native menu (and this submenu) actually
// exists - see `build_app_menu`.
#[cfg(target_os = "macos")]
struct RecentDocumentsMenuState(Mutex<Submenu<tauri::Wry>>);

// Mirrors the frontend's `RecentDocument` shape (see
// src/utils/recentDocuments.ts). `file_path` isn't read on the Rust side -
// the menu only ever displays `file_name` - but it's kept on the payload so
// the shape matches the frontend's own recent-documents record and stays
// self-describing for anyone reading the command signature later.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecentDocumentPayload {
    #[allow(dead_code)]
    file_path: String,
    file_name: String,
}

#[tauri::command]
fn set_unsaved_changes(has_unsaved: bool, state: tauri::State<HasUnsavedChanges>) {
    state.0.store(has_unsaved, Ordering::SeqCst);
}

#[tauri::command]
fn force_quit(app: tauri::AppHandle) {
    if let Some(state) = app.try_state::<HasUnsavedChanges>() {
        state.0.store(false, Ordering::SeqCst);
    }

    app.exit(0);
}

// `window.print()` on the webview opens the OS print panel; on macOS/wry that
// panel has a "Save as PDF" option, so this one command covers both Print
// and Export to PDF from the File menu.
#[tauri::command]
fn print_document(window: tauri::WebviewWindow) -> Result<(), String> {
    window.print().map_err(|error| error.to_string())
}

// 20mm margins expressed in points, matching the `@page { margin: 20mm }`
// rule already used by the print stylesheet (1mm = 72/25.4pt ≈ 2.83465pt).
#[cfg(target_os = "macos")]
const PDF_EXPORT_MARGIN_POINTS: f64 = 56.7;

// A true "Export as PDF": writes straight to `path` with no print panel and
// no print dialog at all, unlike `print_document` above (which opens the OS
// print panel - "Save as PDF" there still needs the user to click through
// it). `with_webview`'s closure runs on the main thread but is fire-and-forget
// from the caller's point of view, so the result comes back over a channel.
#[tauri::command]
fn export_pdf(window: tauri::WebviewWindow, path: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let (result_tx, result_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        window
            .with_webview(move |platform| {
                let outcome = export_pdf_from_webview(&platform, &path);
                let _ = result_tx.send(outcome);
            })
            .map_err(|error| error.to_string())?;

        result_rx
            .recv()
            .map_err(|_| "PDF export did not complete.".to_string())?
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, path);
        Err("PDF export is only available on macOS".into())
    }
}

// Spelling for the rich editor, from the system dictionary every Mac app
// shares (so words learned in another app count here too). The editor sends
// paragraphs here and draws the underlines itself; see
// utils/spellcheck.ts. Off macOS these find nothing: there the webview's own
// spellchecker already checks the whole document.
#[cfg(target_os = "macos")]
fn spell_document_tag() -> isize {
    static TAG: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    *TAG.get_or_init(NSSpellChecker::uniqueSpellDocumentTag)
}

// For each paragraph, its misspelled words as [start, length], counted in
// UTF-16 code units - the same units as JavaScript string offsets.
#[tauri::command]
fn check_spelling(paragraphs: Vec<String>) -> Vec<Vec<[usize; 2]>> {
    #[cfg(target_os = "macos")]
    {
        let checker = NSSpellChecker::sharedSpellChecker();
        let tag = spell_document_tag();

        paragraphs
            .iter()
            .map(|paragraph| {
                let string = NSString::from_str(paragraph);
                // The checker TextEdit uses. The simpler checkSpellingOfString
                // missed typos in short lines like "a list itme here",
                // presumably because it could not tell their language.
                // SAFETY: no options, no orthography and a null word count
                // are all allowed.
                let results = unsafe {
                    checker.checkString_range_types_options_inSpellDocumentWithTag_orthography_wordCount(
                        &string,
                        NSRange::new(0, string.length()),
                        NSTextCheckingType::Spelling.0,
                        None,
                        tag,
                        None,
                        std::ptr::null_mut(),
                    )
                };

                results
                    .iter()
                    .map(|result| {
                        let range = result.range();
                        [range.location, range.length]
                    })
                    .collect()
            })
            .collect()
    }

    #[cfg(not(target_os = "macos"))]
    {
        paragraphs.iter().map(|_| Vec::new()).collect()
    }
}

#[tauri::command]
fn spelling_suggestions(word: String) -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        let string = NSString::from_str(&word);
        NSSpellChecker::sharedSpellChecker()
            .guessesForWordRange_inString_language_inSpellDocumentWithTag(
                NSRange::new(0, string.length()),
                &string,
                None,
                spell_document_tag(),
            )
            .map(|guesses| guesses.iter().map(|guess| guess.to_string()).collect())
            .unwrap_or_default()
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = word;
        Vec::new()
    }
}

// Adds the word to the system dictionary, for good and for every app.
#[tauri::command]
fn learn_spelling(word: String) {
    #[cfg(target_os = "macos")]
    NSSpellChecker::sharedSpellChecker().learnWord(&NSString::from_str(&word));

    #[cfg(not(target_os = "macos"))]
    let _ = word;
}

// Stops flagging the word until the app quits.
#[tauri::command]
fn ignore_spelling(word: String) {
    #[cfg(target_os = "macos")]
    NSSpellChecker::sharedSpellChecker()
        .ignoreWord_inSpellDocumentWithTag(&NSString::from_str(&word), spell_document_tag());

    #[cfg(not(target_os = "macos"))]
    let _ = word;
}

#[tauri::command]
fn open_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !has_supported_url_scheme(trimmed) {
        return Err(format!("Unsupported URL scheme: {url}"));
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(trimmed)
            .spawn()
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        // Not `cmd /C start`: cmd reads `&`, `|` and `%` in the URL as its own
        // syntax, which cut every link with a query string short and let a
        // link like `https://x/&calc` run a program.
        std::process::Command::new("rundll32")
            .arg("url.dll,FileProtocolHandler")
            .arg(url_without_spaces(trimmed))
            .spawn()
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        std::process::Command::new("xdg-open")
            .arg(trimmed)
            .spawn()
            .map_err(|error| error.to_string())?;
        Ok(())
    }
}

// The frontend accepts `HTTPS://` and `Mailto:` too, so this has to as well.
fn has_supported_url_scheme(url: &str) -> bool {
    ["https://", "http://", "mailto:"].iter().any(|scheme| {
        url.get(..scheme.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
    })
}

// rundll32 hands its command line over unparsed, so a space or quote would
// arrive inside the URL wrapped in the quotes Rust added around it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn url_without_spaces(url: &str) -> String {
    url.replace(' ', "%20").replace('"', "%22")
}

// AppKit reports the outcome of an asynchronous print operation by messaging
// a delegate, so there has to be an Objective-C object to receive it. This is
// the whole of it: one method, two flags.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct PdfExportState {
    finished: std::cell::Cell<bool>,
    succeeded: std::cell::Cell<bool>,
}

#[cfg(target_os = "macos")]
define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "SmolMdPdfExportDelegate"]
    #[ivars = PdfExportState]
    struct PdfExportDelegate;

    unsafe impl NSObjectProtocol for PdfExportDelegate {}

    impl PdfExportDelegate {
        #[unsafe(method(printOperationDidRun:success:contextInfo:))]
        fn print_operation_did_run(
            &self,
            _operation: *mut AnyObject,
            success: Bool,
            _context: *mut std::ffi::c_void,
        ) {
            self.ivars().succeeded.set(success.as_bool());
            self.ivars().finished.set(true);
        }
    }
);

#[cfg(target_os = "macos")]
impl PdfExportDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(PdfExportState::default());
        unsafe { msg_send![super(this), init] }
    }
}

// Drives WKWebView's own print machinery directly instead of going through
// wry's `print()`/`print_with_options()`, which always shows the print panel
// (see wry-0.54.4 src/wkwebview/mod.rs, print_with_options). Getting a silent
// save-to-PDF instead means stopping one step earlier: build the
// NSPrintOperation ourselves and point its NSPrintInfo at a file rather than
// a printer.
#[cfg(target_os = "macos")]
fn export_pdf_from_webview(
    platform: &tauri::webview::PlatformWebview,
    path: &str,
) -> Result<(), String> {
    let Some(mtm) = MainThreadMarker::new() else {
        return Err("PDF export has to run on the main thread.".to_string());
    };

    // Safety: on macOS, `PlatformWebview::inner` returns the `WKWebView *`
    // backing this window. `with_webview` runs this closure on the main
    // thread while the window is alive, so the pointer is valid for the
    // duration of this call.
    let webview_ptr = platform.inner() as *mut WKWebView;
    if webview_ptr.is_null() {
        return Err("Could not access the webview to export a PDF.".to_string());
    }
    let webview: &WKWebView = unsafe { &*webview_ptr };

    let can_print = webview.respondsToSelector(objc2::sel!(printOperationWithPrintInfo:));
    if !can_print {
        return Err("This version of macOS cannot export to PDF.".to_string());
    }

    let Some(window) = webview.window() else {
        return Err("Could not find the window to export a PDF from.".to_string());
    };

    // A *copy* of the shared print info, never the shared instance itself.
    // The shared one belongs to the whole application; pointing it at a file
    // would leave every later print job saving to that same path.
    let print_info = NSPrintInfo::sharedPrintInfo().copy();
    print_info.setTopMargin(PDF_EXPORT_MARGIN_POINTS);
    print_info.setRightMargin(PDF_EXPORT_MARGIN_POINTS);
    print_info.setBottomMargin(PDF_EXPORT_MARGIN_POINTS);
    print_info.setLeftMargin(PDF_EXPORT_MARGIN_POINTS);

    let destination_url = NSURL::fileURLWithPath(&NSString::from_str(path));

    // Two attributes on NSPrintInfo turn this into "save straight to a file"
    // rather than "spool to a printer" or "open a preview": the job
    // disposition, and the destination URL under NSPrintJobSavingURL in its
    // attribute dictionary.
    unsafe {
        print_info.setJobDisposition(NSPrintSaveJob);

        let dictionary = print_info.dictionary();
        dictionary.setObject_forKey(
            destination_url.as_ref(),
            ProtocolObject::from_ref(NSPrintJobSavingURL),
        );
    }

    let print_operation: Retained<NSPrintOperation> =
        unsafe { webview.printOperationWithPrintInfo(&print_info) };
    print_operation.setShowsPrintPanel(false);
    print_operation.setShowsProgressPanel(false);

    // This has to be the modal-for-window variant, and the reason is not
    // obvious. WKWebView lays out its printed pages in the web content
    // process, so producing a PDF means waiting on a reply from another
    // process. `runOperation` blocks the main thread outright, so that reply
    // can never arrive: WebKit is left measuring a zero-sized page, decides
    // the document is effectively infinite, and writes blank pages until the
    // disk fills - a two-line document reached 645 MB before it was killed.
    // The modal variant spins the run loop instead, which lets the reply
    // through. Both panels are off, so nothing is shown either way; the panel
    // in wry's own print() comes from wry leaving them on, not from this call.
    let delegate = PdfExportDelegate::new(mtm);
    unsafe {
        print_operation.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
            &window,
            Some(&delegate),
            Some(objc2::sel!(printOperationDidRun:success:contextInfo:)),
            std::ptr::null_mut(),
        );
    }

    // Because it is asynchronous, the run loop has to be pumped here until
    // the delegate hears back. The timeout is a backstop against a wedged web
    // content process; a normal document finishes in well under a second.
    let run_loop = NSRunLoop::currentRunLoop();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);

    while !delegate.ivars().finished.get() {
        if std::time::Instant::now() > deadline {
            return Err("Exporting to PDF timed out.".to_string());
        }

        unsafe {
            let until = NSDate::dateWithTimeIntervalSinceNow(0.02);
            run_loop.runMode_beforeDate(NSDefaultRunLoopMode, &until);
        }
    }

    if delegate.ivars().succeeded.get() {
        Ok(())
    } else {
        Err("Exporting to PDF failed.".to_string())
    }
}

// The Edit menu's checkmark items, so the frontend can set them from its
// saved settings (see `set_edit_menu_checks`). macOS only, like the menu.
#[cfg(target_os = "macos")]
struct EditMenuChecks {
    spelling_while_typing: CheckMenuItem<tauri::Wry>,
    smart_quotes: CheckMenuItem<tauri::Wry>,
    smart_dashes: CheckMenuItem<tauri::Wry>,
}

// Called on startup and after each toggle, so the checkmarks always match
// what the editor is doing (clicking a check item also flips it natively;
// setting it again here is harmless). A no-op off macOS.
// Unused off macOS, but the argument names are what the frontend sends.
#[allow(unused_variables)]
#[tauri::command]
fn set_edit_menu_checks(
    app: tauri::AppHandle,
    spelling_while_typing: bool,
    smart_quotes: bool,
    smart_dashes: bool,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if let Some(checks) = app.try_state::<EditMenuChecks>() {
        for (item, checked) in [
            (&checks.spelling_while_typing, spelling_while_typing),
            (&checks.smart_quotes, smart_quotes),
            (&checks.smart_dashes, smart_dashes),
        ] {
            item.set_checked(checked).map_err(|error| error.to_string())?;
        }
    }

    Ok(())
}

// Rebuilds ONLY the "Open Recent" submenu in place, leaving the rest of the
// native menu untouched. The frontend calls this whenever its own
// `recentDocuments` list changes, since that list (backed by localStorage)
// is the source of truth and the native menu has no other way to learn about
// it. A no-op off macOS, where there is no native menu to update.
#[tauri::command]
fn set_recent_documents(
    app: tauri::AppHandle,
    documents: Vec<RecentDocumentPayload>,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        rebuild_open_recent_submenu(&app, &documents)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, documents);
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn rebuild_open_recent_submenu(
    app: &tauri::AppHandle,
    documents: &[RecentDocumentPayload],
) -> Result<(), String> {
    let Some(state) = app.try_state::<RecentDocumentsMenuState>() else {
        // The menu hasn't finished building yet (or failed to). Nothing to
        // update - the caller will try again the next time recent documents
        // change.
        return Ok(());
    };

    let submenu = state
        .0
        .lock()
        .map_err(|_| "Open Recent menu lock was poisoned".to_string())?;

    for item in submenu.items().map_err(|error| error.to_string())? {
        submenu.remove(&item).map_err(|error| error.to_string())?;
    }

    for (index, document) in documents.iter().enumerate() {
        let item = MenuItem::with_id(
            app,
            format!("recent:{index}"),
            &document.file_name,
            true,
            None::<&str>,
        )
        .map_err(|error| error.to_string())?;

        submenu.append(&item).map_err(|error| error.to_string())?;
    }

    submenu
        .set_enabled(!documents.is_empty())
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn get_startup_markdown_file_path() -> Option<String> {
    find_startup_markdown_file(std::env::args_os().skip(1))
}

#[tauri::command]
fn take_opened_markdown_file_paths(state: tauri::State<OpenedMarkdownFiles>) -> Vec<String> {
    state
        .0
        .lock()
        .map(|mut paths| paths.drain(..).collect())
        .unwrap_or_default()
}

fn read_markdown_file_blocking(path: String) -> Result<String, String> {
    let path = PathBuf::from(path);

    if !is_markdown_path(&path) {
        return Err("Please choose a .md or .markdown file.".to_string());
    }

    fs::read_to_string(&path).map_err(|error| format!("Could not read file: {error}"))
}

// Async, and the read itself runs on a blocking thread. Tauri executes
// synchronous commands on the main thread, and a cloud-backed file that is
// online-only has to be downloaded before its first byte can be read - which
// froze the whole window until the download finished.
#[tauri::command]
async fn read_markdown_file(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || read_markdown_file_blocking(path))
        .await
        .map_err(|error| format!("Could not read file: {error}"))?
}

fn write_markdown_file_blocking(path: String, contents: String) -> Result<(), String> {
    let path = PathBuf::from(path);

    if !is_markdown_path(&path) {
        return Err("Please save as a .md or .markdown file.".to_string());
    }

    if contents.is_empty() && path.exists() && existing_file_has_content(&path)? {
        return Err(
            "Refusing to overwrite an existing non-empty file with empty content.".to_string(),
        );
    }

    write_file_durably(&path, contents.as_bytes())
}

// Same reasoning as read_markdown_file: saving into a cloud folder can block
// for as long as the provider takes, and that must not be the main thread.
#[tauri::command]
async fn write_markdown_file(path: String, contents: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || write_markdown_file_blocking(path, contents))
        .await
        .map_err(|error| format!("Could not finish save: {error}"))?
}

// Images a document links to, by extension. Reading is limited to these so
// the rich view's image loader can't be used to read anything else.
const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "avif", "heic", "tif", "tiff", "ico",
];

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        })
        .unwrap_or(false)
}

// The bytes of an image the document links to, for the rich view to show and
// for "Share as Single File" to pack into the copy. Returned raw (an
// ArrayBuffer on the JS side) rather than as JSON numbers.
#[tauri::command]
async fn read_image_file(path: String) -> Result<tauri::ipc::Response, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let path = PathBuf::from(path);

        if !is_image_path(&path) {
            return Err("Not an image file.".to_string());
        }

        fs::read(&path)
            .map(tauri::ipc::Response::new)
            .map_err(|error| format!("Could not read image: {error}"))
    })
    .await
    .map_err(|error| format!("Could not read image: {error}"))?
}

// Writes a pasted or dropped image into the folder beside the document
// (`notes.md` -> `notes.assets/`) and returns its path relative to the
// document, e.g. `notes.assets/image-20261124-103012.png`. A file of the same
// name with different bytes is never overwritten: the new one gets `-2`,
// `-3`... Identical bytes reuse the file that is already there.
fn save_image_file_blocking(
    document_path: String,
    file_name: String,
    data: String,
) -> Result<String, String> {
    use base64::Engine;

    let document_path = PathBuf::from(document_path);

    if !is_markdown_path(&document_path) {
        return Err("Images can only be saved beside a Markdown document.".to_string());
    }

    let parent = document_path
        .parent()
        .ok_or_else(|| "Could not find the document's folder.".to_string())?;
    let stem = document_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or("document");
    let folder_name = format!("{stem}.assets");
    let requested = Path::new(&file_name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.starts_with('.'))
        .ok_or_else(|| "Invalid image file name.".to_string())?
        .to_string();

    if !is_image_path(Path::new(&requested)) {
        return Err("Not an image file.".to_string());
    }

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|error| format!("Could not read pasted image: {error}"))?;
    let folder = parent.join(&folder_name);
    fs::create_dir_all(&folder)
        .map_err(|error| save_error(&format!("Could not create {folder_name}"), error))?;

    let requested_path = Path::new(&requested);
    let base = requested_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("image")
        .to_string();
    let extension = requested_path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("png")
        .to_string();

    for attempt in 1..1000 {
        let name = if attempt == 1 {
            format!("{base}.{extension}")
        } else {
            format!("{base}-{attempt}.{extension}")
        };
        let candidate = folder.join(&name);

        match fs::read(&candidate) {
            Ok(existing) if existing == bytes => return Ok(format!("{folder_name}/{name}")),
            Ok(_) => continue,
            Err(_) if candidate.exists() => continue,
            Err(_) => {
                write_file_durably(&candidate, &bytes)?;
                return Ok(format!("{folder_name}/{name}"));
            }
        }
    }

    Err("Could not find a free name for the image.".to_string())
}

#[tauri::command]
async fn save_image_file(
    document_path: String,
    file_name: String,
    data: String,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        save_image_file_blocking(document_path, file_name, data)
    })
    .await
    .map_err(|error| format!("Could not save image: {error}"))?
}

fn existing_file_has_content(path: &Path) -> Result<bool, String> {
    let metadata =
        fs::metadata(path).map_err(|error| format!("Could not inspect existing file: {error}"))?;

    Ok(metadata.len() > 0)
}

// The system refused to create or replace files in the folder, as macOS does
// for a document opened straight from a Messages attachment. The frontend
// matches this exact text to offer Save As (see utils/saveSafety.ts).
const SAVE_BLOCKED: &str = "smol_md isn't allowed to save in this folder.";

fn save_error(context: &str, error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        SAVE_BLOCKED.to_string()
    } else {
        format!("{context}: {error}")
    }
}

fn write_file_durably(path: &Path, contents: &[u8]) -> Result<(), String> {
    // Save into the file a symlink points at, rather than replacing the link
    // itself with a regular file and leaving the real file unchanged.
    let path = &fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let existing_permissions = match fs::metadata(path) {
        Ok(metadata) if metadata.permissions().readonly() => {
            return Err("This file is read-only, so it can't be saved over.".to_string());
        }
        Ok(metadata) => Some(metadata.permissions()),
        Err(_) => None,
    };

    let temporary_path = create_temporary_save_path(path)?;
    let write_result = write_temporary_file(&temporary_path, contents)
        .and_then(|()| match existing_permissions {
            // Otherwise a private 0600 note comes back readable by everyone.
            Some(permissions) => fs::set_permissions(&temporary_path, permissions)
                .map_err(|error| save_error("Could not prepare temporary save file", error)),
            None => Ok(()),
        })
        .and_then(|()| replace_file_with_temporary(path, &temporary_path));

    if write_result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }

    write_result
}

fn write_temporary_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| save_error("Could not prepare temporary save file", error))?;

    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("Could not write temporary save file: {error}"))
}

// `rename` replaces the existing file in one step on both platforms (on
// Windows it is MoveFileExW with MOVEFILE_REPLACE_EXISTING). Deleting the
// original first, as this used to, meant a failed rename left no copy at all.
// On Windows an antivirus or sync client often holds the just-written file
// for a moment, so a failed rename is retried briefly before giving up.
fn replace_file_with_temporary(path: &Path, temporary_path: &Path) -> Result<(), String> {
    let mut attempts_left = 5;

    loop {
        match fs::rename(temporary_path, path) {
            Ok(()) => return Ok(()),
            Err(_) if attempts_left > 0 => {
                attempts_left -= 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => return Err(save_error("Could not finish save", error)),
        }
    }
}

fn create_temporary_save_path(path: &Path) -> Result<PathBuf, String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Could not prepare save path.".to_string())?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| format!("Could not prepare save path: {error}"))?
        .as_nanos();

    for attempt in 0..100 {
        let candidate = parent.join(format!(".smol_md.{file_name}.{timestamp}.{attempt}.tmp"));

        if !candidate.exists() {
            return Ok(candidate);
        }
    }

    Err("Could not prepare a temporary save path.".to_string())
}

fn is_markdown_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some(extension) if extension.eq_ignore_ascii_case("md")
            || extension.eq_ignore_ascii_case("markdown")
    )
}

fn find_startup_markdown_file<I>(args: I) -> Option<String>
where
    I: IntoIterator<Item = OsString>,
{
    args.into_iter().find_map(markdown_path_from_arg)
}

fn markdown_path_from_arg(arg: OsString) -> Option<String> {
    let path = arg.to_string_lossy().trim_matches('"').to_string();

    if is_markdown_path(Path::new(&path)) {
        return Some(path);
    }

    None
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn markdown_path_from_url(url: &Url) -> Option<String> {
    url.to_file_path()
        .ok()
        .and_then(|path| markdown_path_from_arg(path.into_os_string()))
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn handle_opened_urls(app: &tauri::AppHandle, urls: Vec<Url>) {
    queue_opened_markdown_files(app, urls.iter().filter_map(markdown_path_from_url).collect());
}

#[cfg_attr(
    not(any(target_os = "macos", target_os = "ios", target_os = "windows")),
    allow(dead_code)
)]
fn queue_opened_markdown_files(app: &tauri::AppHandle, paths: Vec<String>) {
    if paths.is_empty() {
        return;
    }

    if let Some(state) = app.try_state::<OpenedMarkdownFiles>() {
        if let Ok(mut opened_paths) = state.0.lock() {
            opened_paths.extend(paths.clone());
        }
    }

    let _ = app.emit("opened-markdown-files", paths);
}

// The arguments a second launch was given, first one being the program
// itself. A relative path is relative to where that launch was started, not
// to this process.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn markdown_paths_from_second_launch(args: Vec<String>, cwd: &str) -> Vec<String> {
    args.into_iter()
        .skip(1)
        .filter_map(|arg| markdown_path_from_arg(OsString::from(arg)))
        .map(|path| {
            if Path::new(&path).is_absolute() {
                path
            } else {
                Path::new(cwd).join(path).display().to_string()
            }
        })
        .collect()
}

// The default Tauri menu on macOS wires `PredefinedMenuItem::quit` to Cmd+Q, which calls
// AppKit's `terminate:` directly and never emits `RunEvent::ExitRequested` — the unsaved-changes
// prompt below is dead code for that path. It also puts `close_window` on Cmd+W in the Window
// submenu, which steals that accelerator from the webview before our JS keydown handler (which
// closes a tab, or the window with its own confirmation, on the last tab) ever sees it.
//
// So on macOS we register our own menu: a custom "quit" item (routed through `on_menu_event`
// below so we can gate it on unsaved changes) instead of the predefined quit, a full Edit
// submenu so copy/paste/undo/redo keep working, and no Window submenu / close_window item at
// all. File > Close Tab does bind Cmd+W now, but - unlike a predefined close_window item - it's
// routed back through `on_menu_event` to the same frontend handler the old unbound-key path
// called, so closing a tab (or the window, on the last tab) still works the same way.
#[cfg(target_os = "macos")]
fn build_app_menu(app: &tauri::AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let quit_item = MenuItem::with_id(app, "quit", "Quit smol_md", true, Some("CmdOrCtrl+Q"))?;

    let app_menu = Submenu::with_items(
        app,
        "smol_md",
        true,
        &[
            &PredefinedMenuItem::about(app, None, Some(AboutMetadata::default()))?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::services(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, None)?,
            &PredefinedMenuItem::hide_others(app, None)?,
            &PredefinedMenuItem::show_all(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &quit_item,
        ],
    )?;

    // Starts empty and disabled; `set_recent_documents` (called from the
    // frontend on mount and whenever its recent-documents list changes)
    // populates it from the same data the old hamburger menu's "open recent"
    // submenu used, via `RecentDocumentsMenuState` below.
    let open_recent_submenu = Submenu::with_items(app, "Open Recent", true, &[])?;
    open_recent_submenu.set_enabled(false)?;

    let new_item = MenuItem::with_id(app, "new", "New", true, Some("CmdOrCtrl+N"))?;
    let open_item = MenuItem::with_id(app, "open", "Open…", true, Some("CmdOrCtrl+O"))?;
    let close_tab_item = MenuItem::with_id(app, "close-tab", "Close Tab", true, Some("CmdOrCtrl+W"))?;
    let close_all_item = MenuItem::with_id(app, "close-all", "Close All", true, None::<&str>)?;
    let save_item = MenuItem::with_id(app, "save", "Save", true, Some("CmdOrCtrl+S"))?;
    let save_as_item = MenuItem::with_id(
        app,
        "save-as",
        "Save As…",
        true,
        Some("CmdOrCtrl+Shift+S"),
    )?;
    let print_item = MenuItem::with_id(app, "print", "Print…", true, Some("CmdOrCtrl+P"))?;
    let export_pdf_item = MenuItem::with_id(
        app,
        "export-pdf",
        "Export as PDF…",
        true,
        None::<&str>,
    )?;

    let share_single_file_item = MenuItem::with_id(
        app,
        "share-single-file",
        "Share as Single File…",
        true,
        None::<&str>,
    )?;

    let file_menu = Submenu::with_items(
        app,
        "File",
        true,
        &[
            &new_item,
            &open_item,
            &open_recent_submenu,
            &PredefinedMenuItem::separator(app)?,
            &close_tab_item,
            &close_all_item,
            &PredefinedMenuItem::separator(app)?,
            &save_item,
            &save_as_item,
            &PredefinedMenuItem::separator(app)?,
            &print_item,
            &export_pdf_item,
            &share_single_file_item,
        ],
    )?;

    let find_item = MenuItem::with_id(app, "find", "Find", true, Some("CmdOrCtrl+F"))?;

    // The editor does its own spellchecking (see `check_spelling`), so these
    // drive it rather than WebKit's checker. No grammar: the editor only
    // checks spelling. The checkmarks start at the defaults and the frontend
    // corrects them from its saved settings with `set_edit_menu_checks`.
    let check_document_item = MenuItem::with_id(
        app,
        "spelling-next",
        "Check Document Now",
        true,
        Some("CmdOrCtrl+;"),
    )?;
    let spelling_while_typing_item = CheckMenuItem::with_id(
        app,
        "spelling-while-typing",
        "Check Spelling While Typing",
        true,
        true,
        None::<&str>,
    )?;
    let spelling_menu = Submenu::with_items(
        app,
        "Spelling",
        true,
        &[
            &check_document_item,
            &PredefinedMenuItem::separator(app)?,
            &spelling_while_typing_item,
        ],
    )?;

    let smart_quotes_item =
        CheckMenuItem::with_id(app, "smart-quotes", "Smart Quotes", true, false, None::<&str>)?;
    let smart_dashes_item =
        CheckMenuItem::with_id(app, "smart-dashes", "Smart Dashes", true, false, None::<&str>)?;
    let substitutions_menu = Submenu::with_items(
        app,
        "Substitutions",
        true,
        &[&smart_quotes_item, &smart_dashes_item],
    )?;

    let transformations_menu = Submenu::with_items(
        app,
        "Transformations",
        true,
        &[
            &MenuItem::with_id(app, "transform-upper", "Make Upper Case", true, None::<&str>)?,
            &MenuItem::with_id(app, "transform-lower", "Make Lower Case", true, None::<&str>)?,
            &MenuItem::with_id(app, "transform-capitalize", "Capitalize", true, None::<&str>)?,
        ],
    )?;

    let edit_menu = Submenu::with_items(
        app,
        "Edit",
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &find_item,
            &PredefinedMenuItem::separator(app)?,
            &spelling_menu,
            &substitutions_menu,
            &transformations_menu,
        ],
    )?;

    // These route through `on_menu_event` to the frontend, which forwards
    // them to RichEditor's existing formatting commands - see
    // `App.tsx`'s "menu-action" listener. They only do anything while the
    // rich editor is mounted (i.e. not in Source mode).
    let bold_item = MenuItem::with_id(app, "bold", "Bold", true, Some("CmdOrCtrl+B"))?;
    let italic_item = MenuItem::with_id(app, "italic", "Italic", true, Some("CmdOrCtrl+I"))?;
    // Deliberately no accelerator: CmdOrCtrl+Shift+S is already Save As.
    let strikethrough_item =
        MenuItem::with_id(app, "strikethrough", "Strikethrough", true, None::<&str>)?;
    let h1_item = MenuItem::with_id(app, "h1", "Heading 1", true, Some("CmdOrCtrl+1"))?;
    let h2_item = MenuItem::with_id(app, "h2", "Heading 2", true, Some("CmdOrCtrl+2"))?;
    let h3_item = MenuItem::with_id(app, "h3", "Heading 3", true, Some("CmdOrCtrl+3"))?;
    let bullet_list_item =
        MenuItem::with_id(app, "bullet-list", "Bullet List", true, None::<&str>)?;
    let ordered_list_item =
        MenuItem::with_id(app, "ordered-list", "Numbered List", true, None::<&str>)?;
    let convert_bullets_item = MenuItem::with_id(
        app,
        "convert-bullets",
        "Turn • Lines into a List",
        true,
        None::<&str>,
    )?;
    let blockquote_item = MenuItem::with_id(app, "blockquote", "Blockquote", true, None::<&str>)?;
    let code_block_item = MenuItem::with_id(app, "code-block", "Code Block", true, None::<&str>)?;
    let link_item = MenuItem::with_id(app, "link", "Link", true, Some("CmdOrCtrl+K"))?;
    let highlight_item = MenuItem::with_id(app, "highlight", "Highlight", true, None::<&str>)?;

    let format_menu = Submenu::with_items(
        app,
        "Format",
        true,
        &[
            &bold_item,
            &italic_item,
            &strikethrough_item,
            &PredefinedMenuItem::separator(app)?,
            &h1_item,
            &h2_item,
            &h3_item,
            &PredefinedMenuItem::separator(app)?,
            &bullet_list_item,
            &ordered_list_item,
            &convert_bullets_item,
            &blockquote_item,
            &code_block_item,
            &PredefinedMenuItem::separator(app)?,
            &link_item,
            &highlight_item,
        ],
    )?;

    let toggle_mode_item = MenuItem::with_id(
        app,
        "toggle-mode",
        "Toggle Source / Rich",
        true,
        Some("CmdOrCtrl+`"),
    )?;
    let zoom_in_item = MenuItem::with_id(app, "zoom-in", "Zoom In", true, Some("CmdOrCtrl+="))?;
    let zoom_out_item = MenuItem::with_id(app, "zoom-out", "Zoom Out", true, Some("CmdOrCtrl+-"))?;
    let zoom_reset_item =
        MenuItem::with_id(app, "zoom-reset", "Actual Size", true, Some("CmdOrCtrl+0"))?;

    let view_menu = Submenu::with_items(
        app,
        "View",
        true,
        &[
            &toggle_mode_item,
            &PredefinedMenuItem::separator(app)?,
            &zoom_in_item,
            &zoom_out_item,
            &zoom_reset_item,
        ],
    )?;

    // Deliberately no Close Window item: Cmd+W has to reach the webview so the
    // app can close a tab, and only close the window on the last one. A native
    // menu accelerator would swallow the key before JavaScript ever saw it.
    // Cmd+Shift+] / [ is the macOS tab-cycling convention. Ctrl+Tab also
    // works, but that one is handled in the webview (useKeyboardShortcuts).
    let next_tab_item = MenuItem::with_id(
        app,
        "next-tab",
        "Show Next Tab",
        true,
        Some("CmdOrCtrl+Shift+]"),
    )?;
    let previous_tab_item = MenuItem::with_id(
        app,
        "previous-tab",
        "Show Previous Tab",
        true,
        Some("CmdOrCtrl+Shift+["),
    )?;

    let window_menu = Submenu::with_items(
        app,
        "Window",
        true,
        &[
            &next_tab_item,
            &previous_tab_item,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::minimize(app, None)?,
            &PredefinedMenuItem::maximize(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::fullscreen(app, None)?,
        ],
    )?;

    let menu = Menu::with_items(
        app,
        &[
            &app_menu,
            &file_menu,
            &edit_menu,
            &format_menu,
            &view_menu,
            &window_menu,
        ],
    )?;

    app.manage(RecentDocumentsMenuState(Mutex::new(open_recent_submenu)));
    app.manage(EditMenuChecks {
        spelling_while_typing: spelling_while_typing_item,
        smart_quotes: smart_quotes_item,
        smart_dashes: smart_dashes_item,
    });

    Ok(menu)
}

// Quitting from the Dock, at log out or restart, or when another app (an
// installer replacing smol_md) asks it to quit never goes through the menu's
// Quit item. AppKit asks the app delegate `applicationShouldTerminate:`, and
// tao's delegate doesn't answer it, so the app quit at once and unsaved work
// was gone without a word. This adds the answer to tao's delegate: with
// unsaved changes, cancel and let the frontend ask, as Cmd+Q does. The
// frontend's "Close without saving" calls `force_quit`, which clears the flag
// first, so the second ask goes through.
#[cfg(target_os = "macos")]
static QUIT_GUARD_APP: std::sync::OnceLock<tauri::AppHandle> = std::sync::OnceLock::new();

#[cfg(target_os = "macos")]
extern "C-unwind" fn application_should_terminate(
    _this: &AnyObject,
    _cmd: objc2::runtime::Sel,
    _sender: *mut AnyObject,
) -> usize {
    const TERMINATE_CANCEL: usize = 0;
    const TERMINATE_NOW: usize = 1;

    match QUIT_GUARD_APP.get() {
        Some(app) if should_confirm_quit(app) => {
            // The quit may come while smol_md is in the background; bring the
            // window forward so the question is seen.
            if let Some(window) = app.webview_windows().into_values().next() {
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
            }
            let _ = app.emit("quit-requested", ());
            TERMINATE_CANCEL
        }
        _ => TERMINATE_NOW,
    }
}

#[cfg(target_os = "macos")]
fn guard_system_quit(app: &tauri::AppHandle) {
    let _ = QUIT_GUARD_APP.set(app.clone());

    unsafe {
        let ns_app: *mut AnyObject =
            msg_send![objc2::class!(NSApplication), sharedApplication];
        if ns_app.is_null() {
            return;
        }
        let delegate: *mut AnyObject = msg_send![ns_app, delegate];
        if delegate.is_null() {
            return;
        }

        let class = (*delegate).class() as *const objc2::runtime::AnyClass
            as *mut objc2::runtime::AnyClass;
        let imp: objc2::runtime::Imp = std::mem::transmute(
            application_should_terminate
                as extern "C-unwind" fn(&AnyObject, objc2::runtime::Sel, *mut AnyObject) -> usize,
        );
        // NSApplicationTerminateReply is an NSUInteger: "Q", self, _cmd, sender.
        objc2::ffi::class_addMethod(
            class,
            objc2::sel!(applicationShouldTerminate:),
            imp,
            c"Q@:@".as_ptr(),
        );
    }
}

#[cfg(target_os = "macos")]
fn handle_quit_menu_event(app: &tauri::AppHandle) {
    if should_confirm_quit(app) {
        // Let the frontend confirm and call `force_quit` itself, same as the
        // `RunEvent::ExitRequested` path below.
        let _ = app.emit("quit-requested", ());
    } else {
        // Nothing to lose: exit immediately from Rust rather than round-tripping to the
        // frontend, so quitting never depends on the webview/JS still being alive.
        app.exit(0);
    }
}

// WebKit's own spellchecker only checks the words around the text cursor, so
// typos in a file that was opened rather than typed stayed hidden. The editor
// does its own checking through `check_spelling` below, so WebKit's is turned
// off to keep words from getting two underlines. This is the setting behind
// the right-click menu's Spelling and Grammar > Check Spelling While Typing;
// it has to be set before the webview is created, which reads it once. Smart
// quotes and dashes have their own settings and keep working.
#[cfg(target_os = "macos")]
fn turn_off_webkit_spell_checking() {
    let defaults = NSUserDefaults::standardUserDefaults();
    defaults.setBool_forKey(false, &NSString::from_str("WebContinuousSpellCheckingEnabled"));
}

pub fn run() {
    #[cfg(target_os = "macos")]
    turn_off_webkit_spell_checking();

    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();

    // Double-clicking a second file in Explorer started a second copy of the
    // app, with its own window and its own idea of what was unsaved, instead
    // of a new tab. The plugin has to be registered first.
    #[cfg(target_os = "windows")]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            if let Some(window) = app.webview_windows().into_values().next() {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }

            queue_opened_markdown_files(app, markdown_paths_from_second_launch(args, &cwd));
        }));
    }

    builder = builder
        .plugin(tauri_plugin_dialog::init())
        .manage(OpenedMarkdownFiles::default())
        .manage(HasUnsavedChanges::default())
        .invoke_handler(tauri::generate_handler![
            get_startup_markdown_file_path,
            take_opened_markdown_file_paths,
            read_markdown_file,
            write_markdown_file,
            set_unsaved_changes,
            force_quit,
            print_document,
            export_pdf,
            set_recent_documents,
            open_url,
            check_spelling,
            spelling_suggestions,
            learn_spelling,
            ignore_spelling,
            set_edit_menu_checks,
            read_image_file,
            save_image_file
        ]);

    #[cfg(target_os = "macos")]
    {
        builder = builder
            .setup(|app| {
                guard_system_quit(app.handle());
                Ok(())
            })
            .menu(|app| build_app_menu(app))
            .on_menu_event(|app, event| {
                let id = event.id().0.clone();

                if id == "quit" {
                    handle_quit_menu_event(app);
                } else {
                    // Every other menu id (including "recent:<index>") is just
                    // forwarded to the frontend - see App.tsx's "menu-action"
                    // listener, which knows how to dispatch each one.
                    let _ = app.emit("menu-action", id);
                }
            });
    }

    // `decorations: true` in tauri.conf.json is there for macOS, where the
    // native traffic lights sit over the app's own bar in Overlay style. On
    // Windows the same setting draws a full native title bar *above* the
    // custom one the app already renders, so the window arrives with two.
    // Turn the native frame off there and let the custom chrome be the only
    // title bar, which is what the app is built for.
    #[cfg(target_os = "windows")]
    {
        builder = builder.setup(|app| {
            // Every window rather than a lookup by label: the config sets no
            // label, so a lookup would depend on Tauri's default staying
            // "main" and would fail silently if it ever changed.
            for (_label, window) in app.webview_windows() {
                let _ = window.set_decorations(false);
            }

            Ok(())
        });
    }

    builder
        .build(tauri::generate_context!())
        .expect("error while building smol_md")
        .run(|_app, _event| {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            if let RunEvent::Opened { ref urls } = _event {
                handle_opened_urls(_app, urls.clone());
            }

            if let RunEvent::ExitRequested { api, .. } = _event {
                if should_confirm_quit(_app) {
                    api.prevent_exit();
                    let _ = _app.emit("quit-requested", ());
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_a_pasted_image_into_the_documents_assets_folder() {
        use base64::Engine;
        let dir = unique_test_dir("image-save");
        fs::create_dir_all(&dir).unwrap();
        let document = dir.join("My notes.md").display().to_string();
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);

        let first =
            save_image_file_blocking(document.clone(), "image.png".into(), encode(b"one")).unwrap();
        // Same name, same bytes: the file already there is reused.
        let again =
            save_image_file_blocking(document.clone(), "image.png".into(), encode(b"one")).unwrap();
        // Same name, other bytes: never written over.
        let other =
            save_image_file_blocking(document.clone(), "image.png".into(), encode(b"two")).unwrap();

        assert_eq!(first, "My notes.assets/image.png");
        assert_eq!(again, first);
        assert_eq!(other, "My notes.assets/image-2.png");
        assert_eq!(fs::read(dir.join("My notes.assets/image.png")).unwrap(), b"one");
        assert_eq!(fs::read(dir.join("My notes.assets/image-2.png")).unwrap(), b"two");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn image_save_refuses_paths_and_non_images() {
        let dir = unique_test_dir("image-refuse");
        fs::create_dir_all(&dir).unwrap();
        let document = dir.join("notes.md").display().to_string();

        let escaped =
            save_image_file_blocking(document.clone(), "../../evil.png".into(), "AAAA".into())
                .unwrap();
        assert_eq!(escaped, "notes.assets/evil.png");
        assert!(save_image_file_blocking(document.clone(), "notes.md".into(), "AAAA".into()).is_err());
        assert!(save_image_file_blocking(document, ".hidden.png".into(), "AAAA".into()).is_err());
        assert!(!is_image_path(Path::new("/etc/passwd")));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_empty_overwrite_of_existing_non_empty_file() {
        let dir = unique_test_dir("empty-overwrite");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notes.md");
        fs::write(&path, "original").unwrap();

        let result = write_markdown_file_blocking(path.display().to_string(), String::new());

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_existing_file_writes_new_contents_without_backup() {
        let dir = unique_test_dir("overwrite-save");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notes.md");
        fs::write(&path, "original").unwrap();

        write_markdown_file_blocking(path.display().to_string(), "updated".to_string()).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "updated");
        assert!(!PathBuf::from(format!("{}.bak", path.display())).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn save_preserves_cyrillic_text() {
        let dir = unique_test_dir("cyrillic");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("заметка.md");
        let text = "# Привет\n\nТекст заметки.";

        write_markdown_file_blocking(path.display().to_string(), text.to_string()).unwrap();

        assert_eq!(
            read_markdown_file_blocking(path.display().to_string()).unwrap(),
            text
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_through_symlink_updates_the_target() {
        let dir = unique_test_dir("symlink");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.md");
        let link = dir.join("link.md");
        fs::write(&target, "original").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_markdown_file_blocking(link.display().to_string(), "updated".to_string()).unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "updated");
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_test_dir("permissions");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("private.md");
        fs::write(&path, "original").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        write_markdown_file_blocking(path.display().to_string(), "updated".to_string()).unwrap();

        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn reports_a_folder_that_refuses_saving() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_test_dir("save-blocked");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("notes.md");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();

        let result = write_markdown_file_blocking(path.display().to_string(), "new".into());

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(result, Err(SAVE_BLOCKED.to_string()));
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refuses_to_save_over_read_only_file() {
        let dir = unique_test_dir("read-only");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("locked.md");
        fs::write(&path, "original").unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions).unwrap();

        let result = write_markdown_file_blocking(path.display().to_string(), "updated".to_string());

        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = fs::set_permissions(&path, permissions);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn url_scheme_check_ignores_case() {
        assert!(has_supported_url_scheme("HTTPS://example.com"));
        assert!(has_supported_url_scheme("Mailto:me@example.com"));
        assert!(!has_supported_url_scheme("file:///etc/passwd"));
        assert!(!has_supported_url_scheme("http:"));
    }

    #[test]
    fn windows_url_keeps_ampersands_and_encodes_spaces() {
        assert_eq!(
            url_without_spaces("https://x.com/a b?q=1&p=\"2\""),
            "https://x.com/a%20b?q=1&p=%222%22"
        );
    }

    #[test]
    fn second_launch_passes_on_every_markdown_file() {
        let args = vec![
            "C:\\Program Files\\smol_md\\smol_md.exe".to_string(),
            "/notes/a.md".to_string(),
            "/notes/picture.png".to_string(),
            "/notes/b.markdown".to_string(),
        ];

        assert_eq!(
            markdown_paths_from_second_launch(args, "/elsewhere"),
            vec!["/notes/a.md".to_string(), "/notes/b.markdown".to_string()]
        );
    }

    #[test]
    fn second_launch_resolves_relative_paths_against_its_own_folder() {
        let args = vec!["smol_md".to_string(), "todo.md".to_string()];

        assert_eq!(
            markdown_paths_from_second_launch(args, "/home/me/notes"),
            vec!["/home/me/notes/todo.md".to_string()]
        );
    }

    #[test]
    fn startup_file_uses_first_markdown_argument() {
        let args = [
            OsString::from("--ignored"),
            OsString::from("C:\\Notes\\daily.txt"),
            OsString::from("C:\\Notes\\daily.md"),
            OsString::from("C:\\Notes\\other.markdown"),
        ];

        assert_eq!(
            find_startup_markdown_file(args),
            Some("C:\\Notes\\daily.md".to_string())
        );
    }

    #[test]
    fn startup_file_accepts_quoted_windows_paths() {
        let args = [OsString::from("\"C:\\Notes\\daily.markdown\"")];

        assert_eq!(
            find_startup_markdown_file(args),
            Some("C:\\Notes\\daily.markdown".to_string())
        );
    }

    #[test]
    fn opened_url_accepts_markdown_file_urls() {
        let url = Url::from_file_path("/tmp/notes.md").unwrap();

        assert_eq!(
            markdown_path_from_url(&url),
            Some("/tmp/notes.md".to_string())
        );
    }

    #[test]
    fn opened_url_ignores_non_markdown_file_urls() {
        let url = Url::from_file_path("/tmp/notes.txt").unwrap();

        assert_eq!(markdown_path_from_url(&url), None);
    }

    fn unique_test_dir(name: &str) -> PathBuf {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        std::env::temp_dir().join(format!("smol_md-{name}-{timestamp}"))
    }
}
