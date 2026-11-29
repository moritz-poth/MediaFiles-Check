//! The "Media" tab and the media table window: scan the switched-on drives (inventory), sort the files into media,
//! renders and unknown, used or not by the switched-on projects.
use super::*;
use mediafiles_check::avb::MobId;
use mediafiles_check::eta::ScanEta;
use std::time::Instant;
use mediafiles_check::inventory::{self, From, Item, Kind};
use mediafiles_check::media_moves::{self, Action, Step};
use std::sync::atomic::{AtomicBool, Ordering};

/// The checksums of the last scan are still running in the background (user 2026-11-29: work with the scan meanwhile).
/// Until they are done nothing may move files, rename folders or rewrite databases – the manifest would no longer
/// match the drives – and no other scan starts or loads.
static HASHING: AtomicBool = AtomicBool::new(false);

/// Refuses (and logs) while the checksums run.
pub(crate) fn hashing_refused() -> bool {
    let on = HASHING.load(Ordering::SeqCst);
    if on {
        log::write("refused: checksums still running");
    }
    on
}

#[derive(Default)]
pub struct InvState {
    items: Vec<Item>,
    /// projects whose bins were read for the last scan (0: used/unused unknown)
    projects: usize,
    filter: i32,
    /// language of the app (the table window has no menu of its own to tell)
    lang: String,
    /// extra filters of the table (None = all): drive, codec, project
    extra: [Option<String>; 3],
    search: String,
    /// column, descending (default: clip name, A to Z)
    sort: (i32, bool),
    /// selected files (by path, so a new filter or sort keeps them)
    selected: HashSet<PathBuf>,
    /// items in the table, in its order
    shown: Vec<usize>,
    pub win: Win<MediaTableWindow>,
    gate: Arc<Gate>,
    /// filled by the scan thread, taken by Inventory.scanned on the event loop: items, projects read, unreadable
    /// bins, media and renders the projects use that are on none of the scanned drives
    result: Arc<Mutex<Option<Scanned>>>,
    /// the bin chosen for copying or moving its media, and what it uses
    bin: Option<(PathBuf, mediafiles_check::projects::Refs)>,
    /// set aside: unused renders, all renders, unused media; the folders shown (in order)
    aside_options: [bool; 3],
    aside_folders: Vec<PathBuf>,
    /// the action being confirmed and its steps; the run just done (for "Start")
    action: Option<Action>,
    plan: Vec<Step>,
    done: Option<media_moves::Run>,
    /// rebalancing limit (Settings) for the table filter "Full folders"
    limit: usize,
    /// the current scan was loaded without its volumes (look only)
    view_only: bool,
}

/// Folders never set aside from (one path per line), remembered across launches.
fn kept_path() -> Option<PathBuf> {
    app_dir().map(|d| d.join("media-kept-folders.txt"))
}

fn kept_folders() -> HashSet<PathBuf> {
    kept_path().and_then(|p| fs::read_to_string(p).ok()).map(|t| t.lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect()).unwrap_or_default()
}

fn scans_dir() -> PathBuf {
    app_dir().unwrap_or_else(|| PathBuf::from(".")).join("media-scans")
}

/// The last scans (Drives and projects).
fn show_scans(app: &AppWindow) {
    let lang = lang_of(app);
    let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let rows: Vec<FolderRow> = inventory::list_scans(&scans_dir())
        .into_iter()
        .map(|(_, h)| {
            let files = pick(&lang, ["{n} files", "{n} Dateien", "{n} fichiers", "{n} archivos"]).replace("{n}", &h.files.to_string());
            let mut parts = vec![files, h.drives.iter().map(name).collect::<Vec<_>>().join(", ")];
            if !h.projects.is_empty() {
                parts.push(h.projects.iter().map(name).collect::<Vec<_>>().join(", "));
            }
            FolderRow { name: h.date.into(), detail: parts.join(" · ").into(), selected: false }
        })
        .collect();
    let g = app.global::<Inventory>();
    g.set_load_ask(-1);
    g.set_scans(ModelRc::new(VecModel::from(rows)));
}

/// Volumes and projects of a saved scan that are not reachable now (volume name, or project name with its folder).
fn unreachable(head: &inventory::ScanHead) -> Vec<String> {
    let volumes = head.drives.iter().filter(|d| !d.is_dir()).map(|d| volume_name(d));
    let projects = head.projects.iter().filter(|p| !p.is_dir()).map(|p| format!("{} ({})", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), p.parent().map(|f| f.display().to_string()).unwrap_or_default()));
    volumes.chain(projects).collect()
}

/// Remembered scan speeds per drive (time left of the next scan).
fn speeds_path() -> PathBuf {
    app_dir().unwrap_or_else(|| PathBuf::from(".")).join("scan-speed.json")
}

fn journal_path() -> PathBuf {
    app_dir().unwrap_or_else(|| PathBuf::from(".")).join("media-runs.json")
}

fn lang_of(app: &AppWindow) -> String {
    app.get_language().to_string()
}

/// The History of the Media tab (also read by Tasks for databases still to rewrite).
pub fn show_runs(app: &AppWindow) {
    let lang = lang_of(app);
    let (runs, error) = match load_json::<media_moves::Journal>(&journal_path()) {
        Ok(j) => (j, String::new()),
        // shown above the (empty) list – the runs themselves refuse to start then
        Err(e) => (media_moves::Journal::default(), pick(&lang, ["History cannot be read ({e}) – nothing is started until it can", "Verlauf nicht lesbar ({e}) – nichts wird gestartet, bis er lesbar ist", "Historique illisible ({e}) – rien ne démarre tant qu’il ne l’est pas", "Historial ilegible ({e}): no se inicia nada hasta que se pueda leer"]).replace("{e}", &e.to_string())),
    };
    app.global::<Inventory>().set_runs_error(error.into());
    let rows: Vec<RunRow> = runs
        .entries
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let what = match r.action {
                Action::Aside => ["{n} files set aside ({size})", "{n} Dateien beiseitegelegt ({size})", "{n} fichiers mis de côté ({size})", "{n} archivos apartados ({size})"],
                Action::Renderfiles => ["{n} render files into folders of their own ({size})", "{n} Render-Dateien in eigene Ordner ({size})", "{n} fichiers de rendu dans leurs propres dossiers ({size})", "{n} archivos de render en sus propias carpetas ({size})"],
                Action::Copy => ["{n} files of {label} copied ({size})", "{n} Dateien von {label} kopiert ({size})", "{n} fichiers de {label} copiés ({size})", "{n} archivos de {label} copiados ({size})"],
                Action::Move => ["{n} files of {label} moved ({size})", "{n} Dateien von {label} verschoben ({size})", "{n} fichiers de {label} déplacés ({size})", "{n} archivos de {label} movidos ({size})"],
                Action::Swap => ["{n} files moved between the import and the render drive ({size})", "{n} Dateien zwischen Import- und Render-Laufwerk verschoben ({size})", "{n} fichiers déplacés entre le disque d’import et le disque de rendu ({size})", "{n} archivos movidos entre la unidad de importación y la de render ({size})"],
            };
            let text = pick(&lang, what).replace("{n}", &r.moved.len().to_string()).replace("{size}", &size_text(r.bytes(), &lang)).replace("{label}", &r.label);
            let detail = pick(&lang, ["Media · {}", "Medien · {}", "Médias · {}", "Medios · {}"]).replace("{}", &r.date);
            RunRow { text: text.into(), detail: detail.into(), db_done: r.db_done, kind: 2, index: i as i32, date: r.date.clone().into() }
        })
        .collect();
    app.global::<Inventory>().set_runs(ModelRc::new(VecModel::from(rows)));
    show_history(app);
}

/// The files of the current scan for Maintain MXFs › Find duplicates… (empty without a scan).
pub fn dup_candidates(inv: &Inv) -> Vec<mediafiles_check::duplicates::Candidate> {
    inv.borrow().items.iter().map(|i| mediafiles_check::duplicates::Candidate { path: i.path.clone(), size: i.size, id: i.file_id, in_db: i.in_db }).collect()
}

/// The drives of the current scan.
pub fn scanned_roots(inv: &Inv) -> Vec<PathBuf> {
    scanned_drives(&inv.borrow())
}

/// Removes a media run from its journal without undoing it (index -1 = all), see `forget_runs`.
pub fn forget_run(index: i32) -> Result<(), String> {
    let path = journal_path();
    let mut j = load_json::<media_moves::Journal>(&path).map_err(|e| e.to_string())?;
    match usize::try_from(index) {
        Ok(i) if i < j.entries.len() => drop(j.entries.remove(i)),
        Ok(_) => {}
        Err(_) => j.entries.clear(),
    }
    save_json(&j, &path).map_err(|e| e.to_string())
}

/// "drive / folder" of a target folder; everything below "MediaFiles Check Aside" is shown as that folder.
fn folder_label(dir: &Path) -> String {
    if dir.components().any(|c| c.as_os_str() == media_moves::ASIDE_DIR) {
        return media_moves::ASIDE_DIR.to_string();
    }
    let name = |p: Option<&Path>| p.and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{} / {}", name(dir.parent().and_then(Path::parent).and_then(Path::parent)), name(Some(dir)))
}

/// One line per (source folder, target folder) with the number of files.
fn plan_text(steps: &[Step]) -> String {
    let mut lines: Vec<(String, usize)> = vec![];
    for s in steps {
        let line = format!("{} → {}", s.from.parent().map(folder_label).unwrap_or_default(), s.to.parent().map(folder_label).unwrap_or_default());
        match lines.iter_mut().find(|l| l.0 == line) {
            Some(l) => l.1 += 1,
            None => lines.push((line, 1)),
        }
    }
    lines.iter().map(|(l, n)| format!("{l}  ({n})")).collect::<Vec<_>>().join("\n")
}

/// Drives the last scan read, in order (for the two-drive choice).
fn scanned_drives(st: &InvState) -> Vec<PathBuf> {
    let mut d: Vec<PathBuf> = st.items.iter().filter_map(|i| i.path.ancestors().nth(4).map(Path::to_path_buf)).collect();
    d.sort();
    d.dedup();
    d
}

fn show_plan(app: &AppWindow, st: &InvState) {
    let g = app.global::<Inventory>();
    g.set_plan_count(st.plan.len() as i32);
    g.set_plan_size(size_text(st.plan.iter().map(|s| s.size).sum(), &lang_of(app)).into());
    // set aside: the folder list shows where the files come from
    g.set_plan_text(if st.action == Some(Action::Aside) && g.get_task() == 0 { String::new() } else { plan_text(&st.plan) }.into());
}

/// The bin page while its bin is read: nothing planned yet.
fn prepare_bin_page(app: &AppWindow, st: &mut InvState) {
    let g = app.global::<Inventory>();
    st.action = None;
    st.plan.clear();
    // asked every time, also when going from one bin to the next
    g.set_delete_originals(false);
    g.set_task(6);
    show_plan(app, st);
    g.set_view(1);
    app.set_page(Page::Media);
}

/// Plans an action (0 unused aside, 1 renderfiles, 2 two drives, 3 the table's selection aside, 6 a bin's media to a
/// drive) and shows it.
fn prepare(app: &AppWindow, st: &mut InvState, kind: i32, limit: usize) {
    let g = app.global::<Inventory>();
    g.set_mc_running(media_composer_running());
    let all: Vec<&Item> = st.items.iter().collect();
    let (action, plan) = match kind {
        // unknown files are never moved by a rule – only when picked in the table
        0 => {
            if g.get_task() != 0 {
                st.aside_options = [true, false, false];
            }
            let [unused_renders, all_renders, unused_media] = st.aside_options;
            let wanted: Vec<&Item> = all
                .iter()
                .copied()
                .filter(|i| match i.kind {
                    Kind::Render => all_renders || (unused_renders && i.used == Some(false)),
                    Kind::Media => unused_media && i.used == Some(false),
                    Kind::Unknown => false,
                })
                .collect();
            // per folder, largest first; kept folders stay switched off
            let kept = kept_folders();
            let mut folders: Vec<(PathBuf, usize, u64)> = vec![];
            for i in &wanted {
                let dir = i.path.parent().map(Path::to_path_buf).unwrap_or_default();
                match folders.iter_mut().find(|f| f.0 == dir) {
                    Some(f) => {
                        f.1 += 1;
                        f.2 += i.size;
                    }
                    None => folders.push((dir, 1, i.size)),
                }
            }
            folders.sort_by(|a, b| b.2.cmp(&a.2));
            let rows: Vec<FolderRow> = folders
                .iter()
                .map(|(dir, n, size)| FolderRow { name: folder_label(dir).into(), detail: format!("{n} · {}", size_text(*size, &lang_of(app))).into(), selected: !kept.contains(dir) })
                .collect();
            g.set_aside_folders(ModelRc::new(VecModel::from(rows)));
            g.set_aside_options(ModelRc::new(VecModel::from(st.aside_options.to_vec())));
            st.aside_folders = folders.into_iter().map(|f| f.0).collect();
            let chosen: Vec<&Item> = wanted.into_iter().filter(|i| i.path.parent().is_none_or(|d| !kept.contains(d))).collect();
            (Action::Aside, media_moves::plan_aside(&chosen))
        }
        1 => (Action::Renderfiles, media_moves::plan_renderfiles(&all, rebalance::per_folder(limit))),
        2 => {
            let drives = scanned_drives(st);
            g.set_drive_names(ModelRc::new(VecModel::from(drives.iter().map(|d| SharedString::from(volume_name(d))).collect::<Vec<_>>())));
            let (a, b) = (g.get_imports().max(0) as usize, g.get_renders().max(0) as usize);
            let (a, b) = if a < drives.len() && b < drives.len() { (a, b) } else { (0, 1.min(drives.len().saturating_sub(1))) };
            g.set_imports(a as i32);
            g.set_renders(b as i32);
            let plan = if a == b { vec![] } else { media_moves::plan_swap(&all, &drives[a], &drives[b]) };
            g.set_to_renders(plan.iter().filter(|s| s.from.starts_with(&drives[a])).count() as i32);
            g.set_to_imports(plan.iter().filter(|s| s.from.starts_with(&drives[b])).count() as i32);
            (Action::Swap, plan)
        }
        6 => {
            let targets = find_volumes();
            g.set_target_names(ModelRc::new(VecModel::from(targets.iter().map(|d| SharedString::from(volume_name(d))).collect::<Vec<_>>())));
            let t = (g.get_target().max(0) as usize).min(targets.len().saturating_sub(1));
            g.set_target(t as i32);
            let action = if g.get_bin_mode() == 1 { Action::Move } else { Action::Copy };
            let Some((_, refs)) = &st.bin else { return };
            let wanted = |id: &MobId| refs.media.contains(id) || (g.get_bin_renders() && refs.renders.contains(id));
            // Unknown files never move by a rule (only when picked in the table)
            let found: Vec<&Item> = all.iter().copied().filter(|i| !matches!(i.kind, Kind::Unknown) && i.file_id.is_some_and(|id| wanted(&id))).collect();
            let present: HashSet<MobId> = found.iter().filter_map(|i| i.file_id).collect();
            let ids = refs.media.iter().chain(refs.renders.iter().filter(|_| g.get_bin_renders()));
            g.set_bin_missing(ids.filter(|id| !present.contains(*id)).count() as i32);
            (action, targets.get(t).map(|d| media_moves::plan_to_drive(&found, d)).unwrap_or_default())
        }
        _ => (Action::Aside, media_moves::plan_aside(&all.iter().copied().filter(|i| st.selected.contains(&i.path)).collect::<Vec<_>>())),
    };
    st.action = Some(action);
    st.plan = plan;
    // asked anew for every action, kept while the drives are changed
    if g.get_task() != kind {
        g.set_delete_originals(false);
    }
    g.set_task(kind);
    show_plan(app, st);
    g.set_view(1);
    app.set_page(Page::Media);
}

fn confirm(app: &AppWindow, inv: &Inv, renames: &Rc<RefCell<Renames>>) {
    if hashing_refused() {
        return;
    }
    if media_composer_running() {
        app.global::<Inventory>().set_mc_running(true);
        return;
    }
    // a folder renamed for Media Composer must keep exactly its recorded files until it is renamed back
    if renames_open(&renames.borrow()) {
        app.global::<Inventory>().set_error(app.get_txt_renames_open());
        return;
    }
    let (action, steps) = {
        let st = inv.borrow();
        let Some(a) = st.action else { return };
        (a, st.plan.clone())
    };
    let delete = app.global::<Inventory>().get_delete_originals() && matches!(action, Action::Swap | Action::Move);
    let label = inv.borrow().bin.as_ref().filter(|_| matches!(action, Action::Copy | Action::Move)).map(|b| volume_name(&b.0)).unwrap_or_default();
    log::write(&format!("media: {action:?} {} files, delete originals: {delete}", steps.len()));
    let g = app.global::<Inventory>();
    g.set_work_value(0.0);
    g.set_work_text("".into());
    g.set_task(4);
    // the table belongs to the scan before the move
    if let Some(w) = inv.borrow().win.borrow().as_ref() {
        let _ = w.hide();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let weak = app.as_weak();
    std::thread::spawn(move || {
        let progress_to = weak.clone();
        let r = media_moves::execute(action, &steps, delete, &label, &journal_path(), &mut |i, n, name| {
            let (w, name) = (progress_to.clone(), name.to_string());
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = w.upgrade() {
                    let g = w.global::<Inventory>();
                    g.set_work_value(i as f32 / n.max(1) as f32);
                    g.set_work_text(name.into());
                }
            });
        });
        let _ = tx.send(r);
    });
    let (timer, weak, inv) = (Rc::new(slint::Timer::default()), app.as_weak(), inv.clone());
    let t = timer.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || {
        let Ok(result) = rx.try_recv() else { return };
        t.stop();
        let Some(app) = weak.upgrade() else { return };
        let lang = lang_of(&app);
        let g = app.global::<Inventory>();
        show_runs(&app);
        // files moved: the inventory is out of date
        g.set_step(0);
        let mut st = inv.borrow_mut();
        st.items.clear();
        st.selected.clear();
        match result {
            Err(e) => {
                log::write(&format!("media: {action:?} failed: {e}"));
                g.set_task(-1);
                app.set_notice(ModelRc::new(VecModel::from(vec![notice(3, "media", &e.to_string(), 0)])));
                app.set_page(Page::Notice);
            }
            Ok((run, m)) => {
                log::write(&format!("media: {} moved, {} skipped", m.moved, m.skipped.len()));
                for (f, why) in &m.skipped {
                    log::write(&format!("  skipped {f}: {why}"));
                }
                let copied = run.action == Action::Copy;
                g.set_done_copied(copied);
                let text = if copied { ["{n} files copied ({size}).", "{n} Dateien kopiert ({size}).", "{n} fichiers copiés ({size}).", "{n} archivos copiados ({size})."] } else { ["{n} files moved ({size}).", "{n} Dateien verschoben ({size}).", "{n} fichiers déplacés ({size}).", "{n} archivos movidos ({size})."] };
                let mut lines = vec![pick(&lang, text).replace("{n}", &m.moved.to_string()).replace("{size}", &size_text(run.bytes(), &lang))];
                if !m.skipped.is_empty() {
                    lines.push(pick(&lang, ["Left where they are:", "Liegen geblieben:", "Laissés en place :", "Se quedaron:"]).to_string());
                    lines.extend(m.skipped.iter().take(20).map(|(f, why)| format!("· {f} – {why}")));
                }
                lines.extend(run.changed.iter().map(|f| format!("· {}", drive_and_folder(f))));
                g.set_done_summary(lines.join("\n").into());
                g.set_mc_running(media_composer_running());
                let has_run = !run.moved.is_empty();
                st.done = has_run.then_some(run);
                g.set_task(if has_run { 5 } else { -1 });
                if !has_run {
                    app.set_notice(ModelRc::new(VecModel::from(vec![notice(7, &short_list(&m.skipped.iter().map(|s| s.0.clone()).collect::<Vec<_>>()), "", m.skipped.len())])));
                    app.set_page(Page::Notice);
                }
            }
        }
    });
}

/// "Start" after a run (-1) or "Rewrite databases" of a History entry.
fn rewrite(app: &AppWindow, inv: &Inv, renames: &Rc<RefCell<Renames>>, i: i32) {
    if run_going(app) {
        return;
    }
    if renames_open(&renames.borrow()) {
        log::write("refused: folders still renamed for Media Composer");
        return;
    }
    if media_composer_running() {
        app.global::<Inventory>().set_mc_running(true);
        return;
    }
    let path = journal_path();
    let mut rows = vec![];
    match load_json::<media_moves::Journal>(&path) {
        Err(e) => rows.push(notice(3, "media-runs.json", &e.to_string(), 0)),
        Ok(mut journal) => {
            let done = inv.borrow_mut().done.take();
            let index = usize::try_from(i).ok().or_else(|| done.and_then(|d| journal.entries.iter().position(|r| *r == d)));
            if let Some(run) = index.and_then(|i| journal.entries.get_mut(i)) {
                rows = rewrite_folders(&mut renames.borrow_mut(), &run.changed);
                run.db_done = true;
                if let Err(e) = save_json(&journal, &path) {
                    rows.push(notice(3, &path.display().to_string(), &e.to_string(), 0));
                }
            }
        }
    }
    show_renamed(app, &mut renames.borrow_mut());
    show_runs(app);
    app.global::<Inventory>().set_task(-1);
    app.set_notice(ModelRc::new(VecModel::from(rows)));
    app.set_page(Page::Notice);
}

fn undo(app: &AppWindow, renames: &Rc<RefCell<Renames>>, i: i32) {
    if run_going(app) {
        return;
    }
    if renames_open(&renames.borrow()) {
        app.global::<Inventory>().set_error(app.get_txt_renames_open());
        return;
    }
    if media_composer_running() {
        app.global::<Inventory>().set_mc_running(true);
        return;
    }
    let lang = lang_of(app);
    let path = journal_path();
    let mut rows = vec![];
    match load_json::<media_moves::Journal>(&path) {
        Err(e) => rows.push(notice(3, "media-runs.json", &e.to_string(), 0)),
        Ok(mut journal) => {
            let Some(run) = journal.entries.get(i as usize).cloned() else { return };
            match media_moves::undo(&run) {
                Err(e) => rows.push(notice(3, "media", &e.to_string(), 0)),
                Ok(u) => {
                    log::write(&format!("media: undo, {} back, {} skipped", u.moved, u.skipped.len()));
                    rows.push(notice(5, pick(&lang, ["their folders", "ihre Ordner", "leurs dossiers", "sus carpetas"]), "", u.moved));
                    if !u.skipped.is_empty() {
                        rows.push(notice(7, &short_list(&u.skipped.iter().map(|s| s.0.clone()).collect::<Vec<_>>()), "", u.skipped.len()));
                    }
                    // with files left behind the entry stays: they are recorded only here, undo can run again later
                    if u.skipped.is_empty() {
                        journal.entries.remove(i as usize);
                    }
                    if let Err(e) = save_json(&journal, &path) {
                        rows.push(notice(3, &path.display().to_string(), &e.to_string(), 0));
                    }
                    // databases rewritten after the run no longer fit: rewritten again; otherwise the old ones fit again
                    if run.db_done {
                        let changed: Vec<PathBuf> = run.changed.iter().filter(|f| f.is_dir()).cloned().collect();
                        rows.extend(rewrite_folders(&mut renames.borrow_mut(), &changed));
                    }
                }
            }
        }
    }
    show_renamed(app, &mut renames.borrow_mut());
    show_runs(app);
    app.global::<Inventory>().set_step(0);
    app.set_notice(ModelRc::new(VecModel::from(rows)));
    app.set_page(Page::Notice);
}

pub type Inv = Rc<RefCell<InvState>>;

/// A finished (or loaded) scan, handed from the scan thread to the event loop: items, projects read, unreadable
/// bins, media and renders used but on no scanned drive, and the missing media of the projects (Projects tab).
type Scanned = (Vec<Item>, usize, usize, usize, usize, Option<projects::ScanResult>);

fn cache_path() -> Option<PathBuf> {
    app_dir().map(|d| d.join("media-cache.json"))
}

thread_local! {
    /// the current scan (fresh or loaded): its date and the volumes it read
    static SCANNED: RefCell<(String, Vec<PathBuf>)> = RefCell::default();
}

/// What each bin contributed to the last project read (projects::references): unchanged bins are not read again.
fn bin_cache_path() -> Option<PathBuf> {
    app_dir().map(|d| d.join("bin-cache.json"))
}

/// The volumes of the current scan that are connected (Check works on them).
pub fn scanned_volumes() -> Vec<PathBuf> {
    SCANNED.with(|s| s.borrow().1.iter().filter(|p| p.is_dir()).cloned().collect())
}

/// The drive switches (shared with Check and Exchange).
pub fn show_drives(app: &AppWindow, drives: &[(PathBuf, bool)]) {
    app.set_check_volumes(scanned_volumes().iter().map(|p| volume_name(p)).collect::<Vec<_>>().join(", ").into());
    let rows: Vec<DriveRow> = drives.iter().map(|(p, sel)| DriveRow { name: volume_name(p).into(), selected: *sel }).collect();
    let g = app.global::<Inventory>();
    // the Scan tab: connected volumes, with the time of the current scan for those it read
    let (current, scanned) = SCANNED.with(|s| s.borrow().clone());
    // "2026-11-15 16:27" -> "11-15 16:27": with the year the volume names no longer fit
    let current = current.get(5..).unwrap_or(&current).to_string();
    let volumes: Vec<VolumeRow> = drives
        .iter()
        .map(|(p, sel)| VolumeRow { name: shorten(&volume_name(p), NAME_CHARS).into(), files: if scanned.contains(p) { current.clone().into() } else { "".into() }, online: true, selected: *sel })
        .collect();
    g.set_scan_volumes(ModelRc::new(VecModel::from(volumes)));
    g.set_drive_count(drives.iter().filter(|d| d.1).count() as i32);
    g.set_drives(ModelRc::new(VecModel::from(rows)));
}

fn rate_text(r: (u32, u32)) -> String {
    let f = r.0 as f64 / r.1 as f64;
    let s = if r.1 == 1 { r.0.to_string() } else if ((f * 100.0).round() - f * 100.0).abs() < 1e-6 { format!("{f:.2}") } else { format!("{f:.3}") };
    if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
}

/// Length in seconds, if the header knows it.
fn seconds(i: &Item) -> Option<f64> {
    let info = i.info.as_ref()?;
    let (d, r) = (info.duration?, info.rate?);
    Some(d as f64 * r.1 as f64 / r.0 as f64)
}

/// Picture: timecode-like hh:mm:ss:ff; sound: hh:mm:ss.
fn duration_text(i: &Item) -> String {
    let (Some(info), Some(secs)) = (i.info.as_ref(), seconds(i)) else { return String::new() };
    let hms = |s: u64| format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
    match (info.picture, info.rate, info.duration) {
        (Some(_), Some(r), Some(d)) => {
            let fps = (r.0 as f64 / r.1 as f64).round().max(1.0) as u64;
            format!("{}:{:02}", hms(d / fps), d % fps)
        }
        _ => hms(secs.round() as u64),
    }
}

fn sound_text(i: &Item) -> String {
    let Some((hz, bits, ch)) = i.info.as_ref().and_then(|i| i.sound) else { return String::new() };
    let mut parts = vec![];
    if hz > 0 {
        parts.push(format!("{} kHz", rate_text((hz, 1000))));
    }
    if bits > 0 {
        parts.push(format!("{bits} bit"));
    }
    if ch > 1 {
        parts.push(format!("{ch} ch"));
    }
    parts.join(" · ")
}

fn row(i: &Item, selected: bool, lang: &str) -> MediaRow {
    let info = i.info.clone().unwrap_or_default();
    MediaRow {
        clip: info.clip.clone().unwrap_or_default().into(),
        kind: match i.kind {
            Kind::Media => 0,
            Kind::Render => 1,
            Kind::Unknown => 2,
        },
        from: match i.kind_from {
            From::Header => 0,
            From::Project => 1,
            From::Nothing => 2,
        },
        used: i.used.map_or(-1, |u| u as i32),
        codec: info.codec.clone().unwrap_or_default().into(),
        picture: info.picture.map(|(w, h)| format!("{w}×{h}")).unwrap_or_default().into(),
        fps: if info.picture.is_some() { info.rate.map(rate_text).unwrap_or_default() } else { String::new() }.into(),
        duration: duration_text(i).into(),
        sound: sound_text(i).into(),
        size: size_text(i.size, lang).into(),
        project: i.project.clone().unwrap_or_default().into(),
        place: format!("{} / {}", i.drive, i.folder).into(),
        file: i.name().into(),
        selected,
    }
}

/// Drive, codec and project of an item, as the table's extra filters name them.
fn extras(i: &Item) -> [String; 3] {
    [i.drive.clone(), i.info.as_ref().and_then(|x| x.codec.clone()).unwrap_or_default(), i.project.clone().unwrap_or_default()]
}

/// What the table filters "Duplicates" and "Full folders" need: IDs on more than one file, folders ("drive/folder")
/// with more MXF files than the rebalancing limit leaves room for.
#[derive(Default)]
struct Marks {
    dups: HashSet<MobId>,
    full: HashSet<String>,
}

fn marks(st: &InvState) -> Marks {
    let (mut ids, mut folders): (HashMap<MobId, usize>, HashMap<String, usize>) = Default::default();
    for i in &st.items {
        if let Some(id) = i.file_id {
            *ids.entry(id).or_default() += 1;
        }
        *folders.entry(folder_key(i)).or_default() += 1;
    }
    let per = mediafiles_check::rebalance::per_folder(if st.limit == 0 { 5000 } else { st.limit });
    Marks { dups: ids.into_iter().filter(|e| e.1 > 1).map(|e| e.0).collect(), full: folders.into_iter().filter(|e| e.1 > per).map(|e| e.0).collect() }
}

fn folder_key(i: &Item) -> String {
    format!("{}/{}", i.drive, i.folder)
}

fn matches(i: &Item, filter: i32, extra: &[Option<String>; 3], search: &str, m: &Marks) -> bool {
    let kind_ok = match filter {
        1 => i.kind == Kind::Media,
        2 => i.kind == Kind::Media && i.used == Some(false),
        3 => i.kind == Kind::Render,
        4 => i.kind == Kind::Render && i.used == Some(false),
        5 => i.kind == Kind::Unknown,
        6 => i.file_id.is_some_and(|id| m.dups.contains(&id)),
        7 => m.full.contains(&folder_key(i)),
        _ => true,
    };
    if !kind_ok || extra.iter().zip(extras(i)).any(|(f, v)| f.as_ref().is_some_and(|f| *f != v)) {
        return false;
    }
    if search.is_empty() {
        return true;
    }
    let info = i.info.clone().unwrap_or_default();
    [info.clip.unwrap_or_default(), i.name(), info.codec.unwrap_or_default(), i.project.clone().unwrap_or_default(), i.drive.clone(), i.folder.clone()]
        .iter()
        .any(|t| t.to_lowercase().contains(search))
}

fn compare(a: &Item, b: &Item, column: i32) -> std::cmp::Ordering {
    let (ia, ib) = (a.info.clone().unwrap_or_default(), b.info.clone().unwrap_or_default());
    let text = |x: Option<String>| x.unwrap_or_default().to_lowercase();
    let num = |x: Option<f64>, y: Option<f64>| x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal);
    match column {
        0 => text(ia.clip).cmp(&text(ib.clip)),
        1 => (a.kind as u8).cmp(&(b.kind as u8)),
        2 => (a.kind_from as u8).cmp(&(b.kind_from as u8)),
        3 => a.used.cmp(&b.used),
        4 => text(ia.codec).cmp(&text(ib.codec)),
        5 => ia.picture.map(|p| p.0 as u64 * p.1 as u64).cmp(&ib.picture.map(|p| p.0 as u64 * p.1 as u64)),
        6 => num(ia.rate.map(|r| r.0 as f64 / r.1 as f64), ib.rate.map(|r| r.0 as f64 / r.1 as f64)),
        7 => num(seconds(a), seconds(b)),
        8 => ia.sound.cmp(&ib.sound),
        9 => a.size.cmp(&b.size),
        10 => text(a.project.clone()).cmp(&text(b.project.clone())),
        11 => (a.drive.to_lowercase(), a.folder.to_lowercase()).cmp(&(b.drive.to_lowercase(), b.folder.to_lowercase())),
        _ => a.name().to_lowercase().cmp(&b.name().to_lowercase()),
    }
    .then_with(|| a.path.cmp(&b.path))
}

/// Filter, search and sort anew and fill the table window.
fn refresh_table(st: &mut InvState) {
    let search = st.search.trim().to_lowercase();
    let m = marks(st);
    let mut shown: Vec<usize> = (0..st.items.len()).filter(|&i| matches(&st.items[i], st.filter, &st.extra, &search, &m)).collect();
    let (col, down) = st.sort;
    shown.sort_by(|&x, &y| {
        let o = compare(&st.items[x], &st.items[y], col);
        if down { o.reverse() } else { o }
    });
    st.shown = shown;
    let Some(w) = st.win.borrow().as_ref().map(|w| w.as_weak()) else { return };
    let Some(w) = w.upgrade() else { return };
    let rows: Vec<MediaRow> = st.shown.iter().map(|&i| row(&st.items[i], st.selected.contains(&st.items[i].path), &st.lang)).collect();
    // widest text per column (characters; the font is monospaced) for the double-click on a column edge
    let fit: Vec<i32> = (0..13)
        .map(|c| {
            rows.iter()
                .map(|r| match c {
                    0 => r.clip.chars().count(),
                    4 => r.codec.chars().count(),
                    5 => r.picture.chars().count(),
                    6 => r.fps.chars().count(),
                    7 => r.duration.chars().count(),
                    8 => r.sound.chars().count(),
                    9 => r.size.chars().count(),
                    10 => r.project.chars().count(),
                    11 => r.place.chars().count(),
                    12 => r.file.chars().count(),
                    _ => 0,
                })
                .max()
                .unwrap_or(0) as i32
        })
        .collect();
    w.set_fit_chars(ModelRc::new(VecModel::from(fit)));
    let count = |f: i32| st.items.iter().filter(|i| matches(i, f, &st.extra, "", &m)).count() as i32;
    w.set_filter_counts(ModelRc::new(VecModel::from((0..8).map(count).collect::<Vec<_>>())));
    // extra filters: every value present, sorted; the first entry means all
    let lang = st.lang.as_str();
    let all = [["All drives", "Alle Laufwerke", "Tous les disques", "Todas las unidades"], ["All codecs", "Alle Codecs", "Tous les codecs", "Todos los códecs"], ["All projects", "Alle Projekte", "Tous les projets", "Todos los proyectos"]];
    for (k, first) in all.iter().enumerate() {
        let mut values: Vec<String> = st.items.iter().map(|i| extras(i)[k].clone()).filter(|v| !v.is_empty()).collect();
        values.sort_by_key(|v| v.to_lowercase());
        values.dedup();
        let current = st.extra[k].as_ref().and_then(|f| values.iter().position(|v| v == f)).map_or(0, |p| p as i32 + 1);
        let items: Vec<SharedString> = std::iter::once(pick(lang, *first).to_string()).chain(values).map(SharedString::from).collect();
        let model = ModelRc::new(VecModel::from(items));
        match k {
            0 => { w.set_drive_items(model); w.set_drive_filter(current); }
            1 => { w.set_codec_items(model); w.set_codec_filter(current); }
            _ => { w.set_project_items(model); w.set_project_filter(current); }
        }
    }
    w.set_with_projects(st.projects > 0);
    w.set_filter(st.filter);
    w.set_sort_column(col);
    w.set_sort_up(!down);
    let chosen: Vec<&Item> = st.items.iter().filter(|i| st.selected.contains(&i.path)).collect();
    w.set_selected(chosen.len() as i32);
    w.set_selected_size(size_text(chosen.iter().map(|i| i.size).sum(), &st.lang).into());
    w.set_rows(ModelRc::new(VecModel::from(rows)));
    w.set_view_only(st.view_only || HASHING.load(Ordering::SeqCst));
}

/// Numbers of the overview.
fn show_overview(app: &AppWindow, st: &InvState) {
    let g = app.global::<Inventory>();
    let mut counts = [0i32; 7];
    let mut sizes = [0u64; 7];
    for i in &st.items {
        let mut add = |k: usize| {
            counts[k] += 1;
            sizes[k] += i.size;
        };
        match (i.kind, i.used) {
            (Kind::Unknown, _) => add(4),
            (Kind::Media, Some(false)) => add(2),
            (Kind::Render, Some(false)) => add(3),
            (Kind::Media, _) => add(0),
            (Kind::Render, _) => add(1),
        }
        match i.kind {
            Kind::Media => add(5),
            Kind::Render => add(6),
            Kind::Unknown => {}
        }
    }
    g.set_counts(ModelRc::new(VecModel::from(counts.to_vec())));
    g.set_sizes(ModelRc::new(VecModel::from(sizes.iter().map(|s| SharedString::from(size_text(*s, &lang_of(app)))).collect::<Vec<_>>())));
    g.set_files(st.items.len() as i32);
    g.set_total(size_text(st.items.iter().map(|i| i.size).sum(), &lang_of(app)).into());
    g.set_projects(st.projects as i32);
    g.set_unreadable(st.items.iter().filter(|i| i.error.is_some()).count() as i32);
}

fn start_scan(app: &AppWindow, st: &mut InvState, drives: &[(PathBuf, bool)], projects: &[(PathBuf, bool)]) {
    if hashing_refused() {
        return;
    }
    let chosen: Vec<PathBuf> = drives.iter().filter(|d| d.1).map(|d| d.0.clone()).collect();
    let projects: Vec<PathBuf> = projects.iter().filter(|p| p.1).map(|p| p.0.clone()).collect();
    log::write(&format!(
        "media scan: {} | projects: {}",
        chosen.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", "),
        projects.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
    ));
    let g = app.global::<Inventory>();
    g.set_error("".into());
    g.set_work_value(0.0);
    g.set_work_text(app.get_txt_reading_drives());
    g.set_work_eta(-1);
    g.set_step(1);
    g.set_paused(false);
    g.set_cancelling(false);
    g.set_view_only(false);
    st.view_only = false;
    // cancelled: back to the scan that was there before (not to "no scan")
    let had_scan = !st.items.is_empty();
    st.gate = Arc::default();
    let (weak, gate, result) = (app.as_weak(), st.gate.clone(), st.result.clone());
    let checksums_label = app.get_txt_checksums().to_string();
    let with_checksums = g.get_checksums();
    std::thread::spawn(move || {
        let progress_to = weak.clone();
        // ONE time left for the whole scan – listing, headers, checksums, bins – from the speeds of earlier scans
        // (user 2026-11-28: "when can I work again")
        let eta = Arc::new(Mutex::new(ScanEta::new(load_json(&speeds_path()).unwrap_or_default(), with_checksums, !projects.is_empty())));
        // at most 10 updates a second (the last one always)
        let due = |last: &mut Option<Instant>, now: Instant, done: bool| {
            if !done && last.is_some_and(|t| now.duration_since(t) < Duration::from_millis(100)) {
                return false;
            }
            *last = Some(now);
            true
        };
        let show = |w: &slint::Weak<AppWindow>, value: Option<f32>, text: String, left: i32| {
            let w = w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = w.upgrade() {
                    let g = w.global::<Inventory>();
                    if let Some(v) = value {
                        g.set_work_value(v);
                    }
                    g.set_work_text(text.into());
                    g.set_work_eta(left);
                }
            });
        };
        let header_eta = eta.clone();
        let header_last = Mutex::new(None::<Instant>);
        let (header_to, header_base) = (progress_to.clone(), Mutex::new(None::<usize>));
        let progress = move |done: usize, total: usize| {
            let now = Instant::now();
            // the first count is the cached files: only what follows is read
            let base = *header_base.lock().unwrap().get_or_insert(done);
            let left = header_eta.lock().unwrap().headers_done(now, done - base);
            if !due(&mut header_last.lock().unwrap(), now, done >= total) {
                return;
            }
            show(&header_to, Some(done as f32 / total.max(1) as f32), format!("{done} / {total}"), left);
        };
        check_access(&weak, &[chosen.clone(), projects.clone()].concat(), &gate);
        let mut gone = HashMap::new();
        // the listing, kept for the checksums (they list nothing again – user 2026-11-28: every listing took hours)
        let mut lister = fscan::Lister::default();
        let mut hashes: HashMap<String, (u64, u128)> = HashMap::new();
        let hash_cache = exchange_dir().join("cache");
        let (list_eta, list_to, mut list_last) = (eta.clone(), weak.clone(), None::<Instant>);
        let mut events = |e: inventory::ScanEvent| match e {
            inventory::ScanEvent::Drive(drive) => {
                let name = volume_name(drive);
                list_eta.lock().unwrap().drive(&name);
                if with_checksums {
                    hashes = fscan::known_hashes(Some(&hash_cache), &name);
                }
                lister.drive(drive);
            }
            inventory::ScanEvent::File(it, header_cached) => {
                let now = Instant::now();
                let name = it.name();
                let hash_cached = !with_checksums || hashes.get(&format!("{}/{name}", it.folder)).is_some_and(|(s, m)| *s == it.size && *m == it.modified);
                lister.file(name, it.size, it.modified);
                let mut eta = list_eta.lock().unwrap();
                let left = eta.file(now, it.size, header_cached, hash_cached);
                if !due(&mut list_last, now, false) {
                    return;
                }
                let n = eta.listing_share();
                drop(eta);
                show(&list_to, Some(n.unwrap_or(0.0)), format!("{} · {}", it.drive, it.folder), left);
            }
            inventory::ScanEvent::Folder(_, folder, has_db) => {
                lister.folder(folder, has_db);
            }
            inventory::ScanEvent::Planned(..) => list_eta.lock().unwrap().listed(),
        };
        let mut items = inventory::scan(&chosen, cache_path().as_deref(), &mut events, &progress, &gate, &mut gone);
        let (bins_to, bin_eta, mut bin_last) = (weak.clone(), eta.clone(), None::<Instant>);
        let mut bin_progress = move |done: usize, total: usize, bin: &str| {
            let now = Instant::now();
            let left = bin_eta.lock().unwrap().bins(now, done, total);
            if !due(&mut bin_last, now, done >= total) {
                return;
            }
            show(&bins_to, Some(done as f32 / total.max(1) as f32), format!("Bins {done} / {total} · {bin}"), left);
        };
        // the bins are read once (unchanged ones from the cache) for both: used/unused here, missing media (Projects)
        let bins = (!projects.is_empty() && !gate.is_cancelled()).then(|| projects::read_projects(&projects, bin_cache_path().as_deref(), &mut bin_progress, &gate));
        let refs = bins.as_ref().map(projects::references_of);
        // what was measured is true even for a cancelled scan
        let save_speeds = |eta: &Mutex<ScanEta>| {
            if let Err(e) = save_json(&eta.lock().unwrap().speeds(), &speeds_path()) {
                log::write(&format!("  scan speeds not saved: {e}"));
            }
        };
        save_speeds(&eta);
        if gate.is_cancelled() {
            log::write("  media scan cancelled");
            let _ = slint::invoke_from_event_loop(move || weak.upgrade().into_iter().for_each(|w| w.global::<Inventory>().set_step(if had_scan { 2 } else { 0 })));
            return;
        }
        inventory::classify(&mut items, refs.as_ref());
        let failed = refs.as_ref().map_or(0, |r| r.failed.len());
        log::write(&format!(
            "  {} files, {} unreadable, {} bins ({} unreadable)",
            items.len(),
            items.iter().filter(|i| i.error.is_some()).count(),
            refs.as_ref().map_or(0, |r| r.bins),
            failed
        ));
        for (p, e) in refs.iter().flat_map(|r| &r.failed) {
            log::write(&format!("  unreadable bin {}: {e}", p.display()));
        }
        let n = if refs.is_some() { projects.len() } else { 0 };
        let date = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
        let present: HashSet<_> = items.iter().filter_map(|i| i.file_id).collect();
        let missing = |set: Option<&HashSet<_>>| set.map_or(0, |s| s.iter().filter(|id| !present.contains(*id)).count());
        let (mm, mr) = (missing(refs.as_ref().map(|r| &r.media)), missing(refs.as_ref().map(|r| &r.renders)));
        let lost = bins.map(|b| {
            let mut r = projects::scan_of(&b, &present);
            r.mxf_names = gone;
            log::write(&format!("  {} clips, {} media files missing, {} to relink, {} AMA left out, {} without media left out, {} renders missing", r.clips, r.missing.len(), r.relink, r.ama, r.no_media, r.renders));
            r
        });
        // the manifest of the scan before no longer matches this one: Exchange waits for the new checksums
        let _ = fs::remove_file(manifest_path());
        if !with_checksums {
            log::write("  fast scan: no checksums, Exchange manifest removed");
        }
        // kept for the History of scans
        let head = inventory::ScanHead {
            date: date.clone(),
            drives: chosen.clone(),
            projects: if n > 0 { projects.clone() } else { vec![] },
            projects_read: n,
            failed,
            missing: (mm, mr),
            files: items.len(),
        };
        let kept = match inventory::save_scan(&scans_dir(), &head, &items) {
            Ok(head) => {
                if let Some(l) = &lost
                    && let Err(e) = serde_json::to_vec(l).map_err(std::io::Error::other).and_then(|d| fs::write(inventory::extra(&head, "missing"), d))
                {
                    log::write(&format!("  missing media not kept: {e}"));
                }
                Some(head)
            }
            Err(e) => {
                log::write(&format!("  scan not kept: {e}"));
                None
            }
        };
        // the scan is there for every tab now; the checksums follow in the background (user 2026-11-29: hashing
        // takes hours, everything but Exchange can be used meanwhile – only nothing may move files until it is done)
        HASHING.store(with_checksums, Ordering::SeqCst);
        *result.lock().unwrap() = Some((items, n, failed, mm, mr, lost));
        {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    SCANNED.with(|s| *s.borrow_mut() = (date.clone(), chosen));
                    let g = w.global::<Inventory>();
                    g.set_hashing(with_checksums);
                    g.set_hash_cancelling(false);
                    g.set_hash_value(0.0);
                    g.set_hash_text(w.get_txt_checksums());
                    g.set_hash_eta(0);
                    g.set_current(date.into());
                    g.invoke_scanned();
                }
            });
        }
        if !with_checksums {
            return;
        }

        // checksums for Exchange (user 2026-11-15: part of the one scan); only new or changed files are read
        let show_hash = |w: &slint::Weak<AppWindow>, value: f32, text: String, left: i32| {
            let w = w.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = w.upgrade() {
                    let g = w.global::<Inventory>();
                    g.set_hash_value(value);
                    g.set_hash_text(text.into());
                    g.set_hash_eta(left);
                }
            });
        };
        let (hash_to, label) = (weak.clone(), checksums_label.clone());
        let (hash_eta, mut last, mut drive, mut base) = (eta.clone(), None::<Instant>, String::new(), 0u64);
        hash_eta.lock().unwrap().hashing();
        let r = fscan::scan_listed(&lister.volumes, false, Some(&hash_cache), &mut |done, total, place| {
            let now = Instant::now();
            // place = "<drive>/<folder>"; bytes per drive for the time left
            let here = place.split('/').next().unwrap_or("");
            if here != drive {
                drive = here.to_string();
                base = done;
            }
            let left = hash_eta.lock().unwrap().hashed(now, &drive, done - base);
            if !due(&mut last, now, done >= total) {
                return;
            }
            show_hash(&hash_to, done as f32 / total.max(1) as f32, format!("{label} · {}", shorten(place, LINE_CHARS - 30)), left);
        }, &gate);
        save_speeds(&eta);
        match r {
            Ok(r) => {
                r.warnings.iter().for_each(|w| log::write(&format!("  checksum warning: {w}")));
                let _ = fs::create_dir_all(exchange_dir());
                if let Err(e) = r.manifest.save(&manifest_path()) {
                    log::write(&format!("  manifest not saved: {e}"));
                }
                // Load (History) puts it back as Exchange's manifest – unless that scan was deleted meanwhile
                if let Some(head) = kept.filter(|h| h.is_file())
                    && let Err(e) = r.manifest.save(&inventory::extra(&head, "manifest"))
                {
                    log::write(&format!("  manifest not kept: {e}"));
                }
                log::write("  checksums done");
            }
            // cancelled: what was hashed stays in the cache, this scan has no manifest (the next scan goes on)
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => log::write("  checksums cancelled"),
            Err(e) => log::write(&format!("  checksums failed: {e}")),
        }
        HASHING.store(false, Ordering::SeqCst);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                let g = w.global::<Inventory>();
                g.set_hashing(false);
                g.invoke_hashed();
            }
        });
    });
}

fn open_table(app: &AppWindow, inv: &Inv, settings: &Rc<RefCell<Settings>>) {
    inv.borrow_mut().lang = lang_of(app);
    inv.borrow_mut().limit = settings.borrow().limit;
    let win = inv.borrow().win.clone();
    if win.borrow().is_none() {
        *win.borrow_mut() = MediaTableWindow::new().ok();
        if let Some(m) = win.borrow().as_ref() {
            repaint_on_resize!(m);
            forward_menu(&m.global::<Shared>(), &app.as_weak());
            let st = inv.clone();
            m.on_filter_changed(move |f| {
                let mut s = st.borrow_mut();
                s.filter = f;
                refresh_table(&mut s);
            });
            let (st, mw) = (inv.clone(), m.as_weak());
            m.on_extra_changed(move || {
                let w = mw.unwrap();
                let mut s = st.borrow_mut();
                let pick_value = |items: ModelRc<SharedString>, i: i32| (i > 0).then(|| items.row_data(i as usize).map(|v| v.to_string())).flatten();
                s.extra = [pick_value(w.get_drive_items(), w.get_drive_filter()), pick_value(w.get_codec_items(), w.get_codec_filter()), pick_value(w.get_project_items(), w.get_project_filter())];
                refresh_table(&mut s);
            });
            let st = inv.clone();
            m.on_search(move |t| {
                let mut s = st.borrow_mut();
                s.search = t.to_string();
                refresh_table(&mut s);
            });
            let st = inv.clone();
            m.on_sort(move |c| {
                let mut s = st.borrow_mut();
                s.sort = if s.sort.0 == c { (c, !s.sort.1) } else { (c, false) };
                refresh_table(&mut s);
            });
            let st = inv.clone();
            m.on_toggle(move |i| {
                let mut s = st.borrow_mut();
                let Some(path) = s.shown.get(i as usize).map(|&k| s.items[k].path.clone()) else { return };
                if !s.selected.remove(&path) {
                    s.selected.insert(path);
                }
                refresh_table(&mut s);
            });
            let st = inv.clone();
            m.on_select_all(move || {
                let mut s = st.borrow_mut();
                let paths: Vec<PathBuf> = s.shown.iter().map(|&k| s.items[k].path.clone()).collect();
                s.selected.extend(paths);
                refresh_table(&mut s);
            });
            let st = inv.clone();
            m.on_select_none(move || {
                let mut s = st.borrow_mut();
                s.selected.clear();
                refresh_table(&mut s);
            });
            let (st, ww) = (inv.clone(), app.as_weak());
            m.on_save_list(move || save_list(&ww.unwrap(), &st.borrow()));
            let ww = app.as_weak();
            m.on_set_aside(move || {
                let app = ww.unwrap();
                app.global::<Inventory>().invoke_prepare(3);
                let _ = app.show();
            });
            let mw = m.as_weak();
            m.on_close(move || {
                let _ = mw.unwrap().hide();
            });
        }
    }
    refresh_table(&mut inv.borrow_mut());
    if let Some(m) = win.borrow().as_ref() {
        apply_menus(&m.global::<Shared>(), &settings.borrow());
        let _ = m.show();
    }
}

/// The shown rows as a tab-separated text file (opens in a spreadsheet).
fn save_list(app: &AppWindow, st: &InvState) {
    let lang = LANGUAGES.get(app.global::<Shared>().get_language_index() as usize).map_or("en", |l| l.0);
    let name = format!("MediaFiles Check Media {}.txt", chrono::Local::now().format("%Y-%m-%d"));
    let Some(target) = rfd::FileDialog::new().set_file_name(name).add_filter("Text", &["txt"]).save_file() else { return };
    let head = [
        ["Clip", "Clip", "Clip", "Clip"],
        ["Kind", "Art", "Type", "Tipo"],
        ["Known by", "Erkannt durch", "Reconnu par", "Reconocido por"],
        ["Used", "Benutzt", "Utilisé", "Usado"],
        ["Codec", "Codec", "Codec", "Códec"],
        ["Picture", "Bild", "Image", "Imagen"],
        ["fps", "fps", "fps", "fps"],
        ["Duration", "Dauer", "Durée", "Duración"],
        ["Sound", "Ton", "Son", "Sonido"],
        ["Size", "Größe", "Taille", "Tamaño"],
        ["Project", "Projekt", "Projet", "Proyecto"],
        ["Drive / folder", "Laufwerk / Ordner", "Disque / dossier", "Unidad / carpeta"],
        ["File", "Datei", "Fichier", "Archivo"],
    ];
    let mut text = head.iter().map(|h| pick(lang, *h)).collect::<Vec<_>>().join("\t") + "\n";
    for &k in &st.shown {
        let r = row(&st.items[k], false, lang);
        let kind = pick(lang, [["Media", "Medium", "Média", "Medio"], ["Render", "Render", "Rendu", "Render"], ["Unknown", "Unbekannt", "Inconnu", "Desconocido"]][r.kind as usize]);
        let from = [pick(lang, ["header", "Dateikopf", "en-tête", "cabecera"]), pick(lang, ["project", "Projekt", "projet", "proyecto"]), "–"][r.from as usize];
        let used = match r.used {
            1 => pick(lang, ["yes", "ja", "oui", "sí"]),
            0 => pick(lang, ["no", "nein", "non", "no"]),
            _ => "–",
        };
        let cells = [r.clip.to_string(), kind.into(), from.into(), used.into(), r.codec.into(), r.picture.into(), r.fps.into(), r.duration.into(), r.sound.into(), r.size.into(), r.project.into(), r.place.into(), r.file.into()];
        text += &(cells.iter().map(|c| c.replace(['\t', '\n'], " ")).collect::<Vec<_>>().join("\t") + "\n");
    }
    if let Err(e) = fs::write(&target, text) {
        log::write(&format!("save media list {}: {e}", target.display()));
        app.global::<Inventory>().set_error(format!("{}: {e}", target.display()).into());
    }
}

pub fn wire(app: &AppWindow, inv: &Inv, drives: &Drives, projects: &Rc<RefCell<ProjectsState>>, settings: &Rc<RefCell<Settings>>, renames: &Rc<RefCell<Renames>>) {
    let g = app.global::<Inventory>();
    show_drives(app, &drives.borrow());
    show_runs(app);
    g.set_checksums(settings.borrow().checksums);
    g.on_checksums_changed({
        let settings = settings.clone();
        move |on| {
            settings.borrow_mut().checksums = on;
            save_settings(&settings.borrow());
        }
    });
    g.on_prepare({
        let (ww, inv, settings) = (app.as_weak(), inv.clone(), settings.clone());
        move |k| prepare(&ww.unwrap(), &mut inv.borrow_mut(), k, settings.borrow().limit)
    });
    g.on_aside_option({
        let (ww, inv, settings) = (app.as_weak(), inv.clone(), settings.clone());
        move |i| {
            let mut st = inv.borrow_mut();
            if let Some(o) = st.aside_options.get_mut(i as usize) {
                *o = !*o;
            }
            prepare(&ww.unwrap(), &mut st, 0, settings.borrow().limit);
        }
    });
    g.on_toggle_folder({
        let (ww, inv, settings) = (app.as_weak(), inv.clone(), settings.clone());
        move |i| {
            let mut st = inv.borrow_mut();
            let Some(dir) = st.aside_folders.get(i as usize).cloned() else { return };
            let mut kept = kept_folders();
            if !kept.remove(&dir) {
                kept.insert(dir);
            }
            if let Some(p) = kept_path() {
                let mut lines: Vec<String> = kept.iter().map(|d| d.display().to_string()).collect();
                lines.sort();
                let _ = fs::create_dir_all(p.parent().unwrap());
                // comfort only: if it cannot be saved, the folder is still kept for this run
                let _ = fs::write(p, lines.join("\n"));
            }
            prepare(&ww.unwrap(), &mut st, 0, settings.borrow().limit);
        }
    });
    g.on_choose_bin({
        let (ww, inv, settings, projects) = (app.as_weak(), inv.clone(), settings.clone(), projects.clone());
        move || {
            let app = ww.unwrap();
            let start = projects.borrow().projects.first().and_then(|p| p.0.parent().map(Path::to_path_buf));
            let mut dialog = rfd::FileDialog::new().add_filter("Avid bin", &["avb"]);
            if let Some(dir) = start {
                dialog = dialog.set_directory(dir);
            }
            let Some(path) = dialog.pick_file() else { return };
            let g = app.global::<Inventory>();
            g.set_bin_name(volume_name(&path).trim_end_matches(".avb").into());
            g.set_bin_reading(true);
            inv.borrow_mut().bin = None;
            prepare_bin_page(&app, &mut inv.borrow_mut());
            // a bin that takes clips from other bins reads its whole project: in the background
            let (tx, rx) = std::sync::mpsc::channel();
            let p = path.clone();
            std::thread::spawn(move || {
                let _ = tx.send(projects::bin_refs(&p));
            });
            let (timer, weak, inv, settings) = (Rc::new(slint::Timer::default()), app.as_weak(), inv.clone(), settings.clone());
            let t = timer.clone();
            timer.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || {
                let Ok(r) = rx.try_recv() else { return };
                t.stop();
                let Some(app) = weak.upgrade() else { return };
                let g = app.global::<Inventory>();
                g.set_bin_reading(false);
                match r {
                    Ok(refs) => {
                        log::write(&format!("bin {}: {} media, {} renders", path.display(), refs.media.len(), refs.renders.len()));
                        inv.borrow_mut().bin = Some((path.clone(), refs));
                        prepare(&app, &mut inv.borrow_mut(), 6, settings.borrow().limit);
                    }
                    Err(e) => {
                        g.set_task(-1);
                        g.set_error(format!("{}: {e}", path.display()).into());
                    }
                }
            });
        }
    });
    g.on_bin_changed({
        let (ww, inv, settings) = (app.as_weak(), inv.clone(), settings.clone());
        move || prepare(&ww.unwrap(), &mut inv.borrow_mut(), 6, settings.borrow().limit)
    });
    g.on_swap_changed({
        let (ww, inv, settings) = (app.as_weak(), inv.clone(), settings.clone());
        move || prepare(&ww.unwrap(), &mut inv.borrow_mut(), 2, settings.borrow().limit)
    });
    g.on_confirm({
        let (ww, inv, renames) = (app.as_weak(), inv.clone(), renames.clone());
        move || confirm(&ww.unwrap(), &inv, &renames)
    });
    g.on_db({
        let (ww, inv, renames) = (app.as_weak(), inv.clone(), renames.clone());
        move |i| rewrite(&ww.unwrap(), &inv, &renames, i)
    });
    g.on_undo({
        let (ww, renames) = (app.as_weak(), renames.clone());
        move |i| undo(&ww.unwrap(), &renames, i)
    });
    g.on_toggle_drive({
        let (ww, drives) = (app.as_weak(), drives.clone());
        move |i| toggle_drive(&ww.unwrap(), &drives, i)
    });
    g.on_scan({
        let (ww, inv, drives, projects) = (app.as_weak(), inv.clone(), drives.clone(), projects.clone());
        move || start_scan(&ww.unwrap(), &mut inv.borrow_mut(), &drives.borrow(), &projects.borrow().projects)
    });
    g.on_pause({
        let inv = inv.clone();
        move |on| inv.borrow().gate.pause(on)
    });
    g.on_cancel({
        let inv = inv.clone();
        move || inv.borrow().gate.cancel()
    });
    g.on_scanned({
        let (ww, inv, drives, project_st) = (app.as_weak(), inv.clone(), drives.clone(), projects.clone());
        move || {
            let app = ww.unwrap();
            // "scanned <time>" next to the volumes the scan read; file counts from the new manifest
            show_drives(&app, &drives.borrow());
            show_volumes(&app, &drives.borrow());
            let mut st = inv.borrow_mut();
            let Some((items, projects, failed, missing_media, missing_renders, lost)) = st.result.lock().unwrap().take() else { return };
            // MXF files in no database whose header could not be read: clips using them count as missing
            let unknown = items.iter().filter(|i| !i.in_db && i.error.is_some()).count();
            show_project_result(&app, &mut project_st.borrow_mut(), lost, unknown);
            app.global::<Inventory>().set_missing_media(missing_media as i32);
            app.global::<Inventory>().set_missing_renders(missing_renders as i32);
            let present: HashSet<PathBuf> = items.iter().map(|i| i.path.clone()).collect();
            st.selected.retain(|p| present.contains(p));
            st.items = items;
            st.projects = projects;
            let names: Vec<SharedString> = scanned_drives(&st).iter().map(|d| SharedString::from(volume_name(d))).collect();
            app.global::<Inventory>().set_drive_names(ModelRc::new(VecModel::from(names)));
            show_overview(&app, &st);
            let g = app.global::<Inventory>();
            g.set_failed_bins(failed as i32);
            g.set_step(2);
            g.set_view(1);
            refresh_table(&mut st);
            drop(st);
            show_scans(&app);
        }
    });
    // checksums done (or cancelled): Exchange gets its manifest, the actions are unlocked
    g.on_hashed({
        let (ww, inv, drives) = (app.as_weak(), inv.clone(), drives.clone());
        move || {
            let app = ww.unwrap();
            show_volumes(&app, &drives.borrow());
            refresh_table(&mut inv.borrow_mut());
        }
    });
    g.on_ask_load({
        let ww = app.as_weak();
        move |i| {
            let app = ww.unwrap();
            let g = app.global::<Inventory>();
            let Some((_, head)) = inventory::list_scans(&scans_dir()).into_iter().nth(i as usize) else { return };
            g.set_load_missing(unreachable(&head).join(", ").into());
            g.set_load_ask(i);
        }
    });
    g.on_load_scan({
        let (ww, inv, drives, projects) = (app.as_weak(), inv.clone(), drives.clone(), projects.clone());
        move |i, view_only| {
            let app = ww.unwrap();
            if hashing_refused() {
                return;
            }
            let Some((path, head)) = inventory::list_scans(&scans_dir()).into_iter().nth(i as usize) else { return };
            // connected in the meantime or not: checked again (look only: loaded anyway, the actions stay locked)
            let missing = unreachable(&head);
            if !view_only && !missing.is_empty() {
                app.global::<Inventory>().set_load_missing(missing.join(", ").into());
                return;
            }
            match inventory::load_scan(&path, cache_path().as_deref()) {
                Ok(items) => {
                    log::write(&format!("media scan loaded: {} ({} files)", head.date, items.len()));
                    let view_only = view_only && !missing.is_empty();
                    app.global::<Inventory>().set_view_only(view_only);
                    inv.borrow_mut().view_only = view_only;
                    // the volumes and projects of that scan switched on, everything else off (look only: the
                    // switches of the connected drives stay as they are)
                    if !view_only {
                        let mut d = drives.borrow_mut();
                        for x in d.iter_mut() {
                            x.1 = head.drives.contains(&x.0);
                        }
                        save_drives_off(&d);
                    }
                    if let Some(folder) = head.projects.first().and_then(|p| p.parent()) {
                        if let Some(f) = projects_folder_file().filter(|_| folder.is_dir()) {
                            let _ = fs::write(f, folder.display().to_string());
                        }
                        let mut st = projects.borrow_mut();
                        load_projects(&app, &mut st, folder);
                    }
                    {
                        let mut st = projects.borrow_mut();
                        for p in st.projects.iter_mut() {
                            p.1 = head.projects.contains(&p.0);
                        }
                        show_projects(&app, &st);
                    }
                    // Exchange's manifest of that scan (older saved scans have none: the current one stays)
                    let kept = inventory::extra(&path, "manifest");
                    if kept.is_file()
                        && let Err(e) = fs::copy(&kept, manifest_path())
                    {
                        log::write(&format!("  manifest not restored: {e}"));
                    }
                    SCANNED.with(|s| *s.borrow_mut() = (head.date.clone(), head.drives.clone()));
                    show_drives(&app, &drives.borrow());
                    show_volumes(&app, &drives.borrow());
                    let lost = fs::read(inventory::extra(&path, "missing")).ok().and_then(|d| serde_json::from_slice(&d).ok());
                    *inv.borrow().result.lock().unwrap() = Some((items, head.projects_read, head.failed, head.missing.0, head.missing.1, lost));
                    let g = app.global::<Inventory>();
                    g.set_current(head.date.into());
                    g.invoke_scanned();
                    g.set_scan_view(0);
                }
                Err(e) => app.global::<Inventory>().set_error(format!("{}: {e}", head.date).into()),
            }
        }
    });
    show_scans(app);
    g.on_delete_scan({
        let ww = app.as_weak();
        move |which| {
            let app = ww.unwrap();
            // × and "Delete all…" both ask first (user 2026-11-16)
            {
                let lang = app.get_language().to_string();
                let scans = app.global::<Inventory>().get_scans();
                let n = scans.row_count();
                let one = usize::try_from(which).ok().and_then(|i| scans.row_data(i));
                let q = if let Some(sc) = one {
                    pick(&lang, [
                        "Really delete the scan from {}? This cannot be undone.",
                        "Wirklich den Scan vom {} löschen? Das lässt sich nicht rückgängig machen.",
                        "Vraiment supprimer l’analyse du {} ? C’est irréversible.",
                        "¿Borrar de verdad el análisis del {}? No se puede deshacer.",
                    ]).replace("{}", &sc.name)
                } else if n == 1 {
                    pick(&lang, [
                        "Really delete the scan? This cannot be undone.",
                        "Wirklich den Scan löschen? Das lässt sich nicht rückgängig machen.",
                        "Vraiment supprimer l’analyse ? C’est irréversible.",
                        "¿Borrar de verdad el análisis? No se puede deshacer.",
                    ]).to_string()
                } else {
                    pick(&lang, [
                        "Really delete all {n} scans? This cannot be undone.",
                        "Wirklich alle {n} Scans löschen? Das lässt sich nicht rückgängig machen.",
                        "Vraiment supprimer les {n} analyses ? C’est irréversible.",
                        "¿Borrar de verdad los {n} análisis? No se puede deshacer.",
                    ]).replace("{n}", &n.to_string())
                };
                sure_delete(&app, &q, move |app| {
                    // the list shows list_scans in the same order (newest first); -1 = all
                    for (i, (path, head)) in inventory::list_scans(&scans_dir()).into_iter().enumerate() {
                        if which < 0 || i == which as usize {
                            log::write(&format!("media scan deleted: {}", head.date));
                            inventory::delete_scan(&path);
                        }
                    }
                    show_scans(app);
                });
            }
        }
    });
    g.on_go_scan({
        let ww = app.as_weak();
        move || ww.unwrap().invoke_select_tab(6)
    });
    g.on_show_table({
        let (ww, inv, settings) = (app.as_weak(), inv.clone(), settings.clone());
        move || open_table(&ww.unwrap(), &inv, &settings)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_and_lengths() {
        assert_eq!(rate_text((25, 1)), "25");
        assert_eq!(rate_text((30000, 1001)), "29.97");
        assert_eq!(rate_text((24000, 1001)), "23.976");
        assert_eq!(rate_text((48000, 1000)), "48");
        let mut it = Item {
            path: "/V/a.mxf".into(),
            drive: "V".into(),
            folder: "1".into(),
            size: 0,
            modified: 0,
            info: Some(mediafiles_check::mxf::Info { picture: Some((1920, 1080)), rate: Some((25, 1)), duration: Some(25 * 61 + 3), ..Default::default() }),
            error: None,
            file_id: None,
            master_id: None,
            project: None,
            in_db: false,
            kind: Kind::Media,
            kind_from: From::Header,
            used: None,
        };
        assert_eq!(duration_text(&it), "00:01:01:03");
        it.info = Some(mediafiles_check::mxf::Info { rate: Some((48000, 1)), duration: Some(48000 * 10), sound: Some((48000, 24, 2)), ..Default::default() });
        assert_eq!((duration_text(&it), sound_text(&it)), ("00:00:10".to_string(), "48 kHz · 24 bit · 2 ch".to_string()));
    }
}
