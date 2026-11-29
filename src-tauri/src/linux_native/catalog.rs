use super::i18n as l10n;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use adw::prelude::*;

const SUGGESTION_BATCH: usize = 4;

#[cfg(test)]
type RegistryFetch = std::sync::Arc<
    dyn Fn(&str) -> Result<Vec<crate::catalog::CatalogEntry>, crate::catalog::RegistryStatus>
        + Send
        + Sync,
>;

#[derive(Clone, PartialEq, Eq)]
struct CatalogSnapshot {
    entries: Vec<crate::catalog::CatalogEntry>,
    existing: HashSet<String>,
}

#[derive(Clone, Default)]
struct SuggestionState {
    entries: Vec<crate::catalog::CatalogEntry>,
    existing: HashSet<String>,
    registry_status: Option<crate::catalog::RegistryStatus>,
}

#[derive(Clone)]
pub(super) struct CatalogPage {
    pub(super) root: gtk::Box,
    search: gtk::SearchEntry,
    suggestion_popover: gtk::Popover,
    suggestion_list: gtk::Box,
    server_count: gtk::Label,
    list: gtk::Box,
    feedback: gtk::Label,
    request_generation: Rc<Cell<u64>>,
    suggestion_generation: Rc<Cell<u64>>,
    suggestion_timer: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    suggestion_state: Rc<RefCell<SuggestionState>>,
    suggestion_limit: Rc<Cell<usize>>,
    rendered: Rc<RefCell<Option<CatalogSnapshot>>>,
    pending_notice: Rc<RefCell<Option<String>>>,
    feedback_timer: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    /// Self-hosted entries are configured in the Add server editor rather than
    /// added in one click, so Catalog needs the page that owns it.
    server_page: super::ServerPage,
    #[cfg(test)]
    registry_fetch: Rc<RefCell<Option<RegistryFetch>>>,
    #[cfg(test)]
    completed_suggestions: Rc<Cell<u64>>,
}

impl CatalogPage {
    pub(super) fn new(server_page: super::ServerPage) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("toolport-content");
        let header = super::page_header::PageHeader::new(
            crate::i18n::msg("Catalog"),
            crate::i18n::msg("Add MCP servers from the registry"),
        );
        let back = header.set_back(
            crate::i18n::msg("Servers"),
            crate::i18n::msg("Back to servers"),
        );
        let app = server_page.app.clone();
        back.connect_clicked(move |_| {
            app.activate_action("show-servers", None);
        });
        let refresh = super::header_icon_button("view-refresh-symbolic");
        l10n::bind_tooltip(&refresh, "Refresh catalog");
        header.add_action(&refresh);
        root.append(&header.root);

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        let page = super::page_body(14);
        let search = {
            let widget = gtk::SearchEntry::builder()
                .placeholder_text(crate::i18n::tr(
                    "Search servers, categories, or capabilities",
                ))
                .hexpand(true)
                .css_classes(["toolport-search"])
                .build();
            l10n::bind_placeholder(&widget, "Search servers, categories, or capabilities");
            widget
        };
        // A layout-managed parent allocates the popover's native surface.
        // SearchEntry allocates only its own text and icons.
        let search_row = gtk::Box::new(gtk::Orientation::Vertical, 0);
        search_row.append(&search);
        page.append(&search_row);
        let suggestion_list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let suggestion_popover = gtk::Popover::new();
        super::quiet_tooltips::guard_popover(&suggestion_popover);
        suggestion_popover.add_css_class("toolport-catalog-suggestions");
        suggestion_popover.set_has_arrow(false);
        suggestion_popover.set_position(gtk::PositionType::Bottom);
        suggestion_popover.set_halign(gtk::Align::Start);
        // An autohiding GTK popover takes the keyboard grab when it opens.
        // Search suggestions must stay pointer-interactive without stealing
        // typing or Backspace from their entry.
        suggestion_popover.set_autohide(false);
        suggestion_popover.set_child(Some(&suggestion_list));
        suggestion_popover.set_parent(&search_row);
        let feedback = gtk::Label::builder()
            .halign(gtk::Align::Fill)
            .xalign(0.0)
            .wrap(true)
            .css_classes(["toolport-feedback"])
            .build();
        feedback.set_visible(false);
        page.append(&feedback);
        let server_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        server_header.append(&{
            let widget = gtk::Label::builder()
                .label(crate::i18n::tr("Servers"))
                .halign(gtk::Align::Start)
                .hexpand(true)
                .css_classes(["heading"])
                .build();
            l10n::bind_label(&widget, "Servers");
            widget
        });
        let server_count = gtk::Label::builder()
            .halign(gtk::Align::End)
            .css_classes(["caption", "toolport-muted"])
            .build();
        server_header.append(&server_count);
        page.append(&server_header);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 10);
        page.append(&list);
        scroller.set_child(Some(&page));
        root.append(&scroller);

        let catalog = Self {
            root,
            search,
            suggestion_popover,
            suggestion_list,
            server_count,
            list,
            feedback,
            request_generation: Rc::new(Cell::new(0)),
            suggestion_generation: Rc::new(Cell::new(0)),
            suggestion_timer: Rc::new(RefCell::new(None)),
            suggestion_state: Rc::new(RefCell::new(SuggestionState::default())),
            suggestion_limit: Rc::new(Cell::new(SUGGESTION_BATCH)),
            rendered: Rc::new(RefCell::new(None)),
            pending_notice: Rc::new(RefCell::new(None)),
            feedback_timer: Rc::new(RefCell::new(None)),
            server_page,
            #[cfg(test)]
            registry_fetch: Default::default(),
            #[cfg(test)]
            completed_suggestions: Default::default(),
        };
        let page_for_refresh = catalog.clone();
        refresh.connect_clicked(move |_| page_for_refresh.refresh());
        let page_for_activate = catalog.clone();
        catalog.search.connect_activate(move |entry| {
            page_for_activate.cancel_suggestion_timer();
            page_for_activate.load_suggestions(entry.text().as_str());
        });
        let page_for_change = catalog.clone();
        catalog.search.connect_search_changed(move |entry| {
            if entry.text().is_empty() {
                page_for_change.close_suggestions();
            } else {
                page_for_change.schedule_suggestions(entry.text().as_str());
            }
        });
        // Escape closes the suggestions, from the search field (GTK's
        // stop-search) or from inside the list after a click moved focus.
        // With the list already closed, Escape clears the search, as in the
        // React catalog.
        let page_for_stop = catalog.clone();
        catalog.search.connect_stop_search(move |entry| {
            if page_for_stop.suggestion_popover.is_visible() {
                page_for_stop.close_suggestions();
            } else {
                entry.set_text("");
            }
        });
        // Capture runs before GTK's own popover key handling, which would
        // otherwise pop down without returning focus to the search.
        let escape = gtk::EventControllerKey::new();
        escape.set_propagation_phase(gtk::PropagationPhase::Capture);
        let page_for_escape = catalog.clone();
        escape.connect_key_pressed(move |_, key, _, _| {
            if key != gtk::gdk::Key::Escape {
                return gtk::glib::Propagation::Proceed;
            }
            page_for_escape.close_suggestions();
            page_for_escape.search.grab_focus();
            gtk::glib::Propagation::Stop
        });
        catalog.suggestion_popover.add_controller(escape);
        let outside_click = gtk::GestureClick::new();
        outside_click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let page_for_outside = catalog.clone();
        outside_click.connect_pressed(move |_, _, x, y| {
            if !page_for_outside.suggestion_popover.is_visible() {
                return;
            }
            let inside_search = page_for_outside
                .search
                .compute_bounds(&page_for_outside.root)
                .is_some_and(|bounds| {
                    let x = x as f32;
                    let y = y as f32;
                    x >= bounds.x()
                        && x <= bounds.x() + bounds.width()
                        && y >= bounds.y()
                        && y <= bounds.y() + bounds.height()
                });
            if !inside_search {
                page_for_outside.close_suggestions();
            }
        });
        catalog.root.add_controller(outside_click);
        catalog
    }

    pub(super) fn refresh(&self) {
        self.load_popular();
    }

    fn cancel_suggestion_timer(&self) {
        if let Some(timer) = self.suggestion_timer.borrow_mut().take() {
            timer.remove();
        }
    }

    fn close_suggestions(&self) {
        self.cancel_suggestion_timer();
        self.suggestion_generation
            .set(self.suggestion_generation.get().wrapping_add(1));
        self.suggestion_popover.popdown();
    }

    fn schedule_suggestions(&self, query: &str) {
        self.cancel_suggestion_timer();
        let Some((query, generation)) = self.begin_suggestions(query) else {
            return;
        };
        let page = self.clone();
        let timer =
            gtk::glib::timeout_add_local_once(std::time::Duration::from_millis(120), move || {
                page.suggestion_timer.borrow_mut().take();
                page.load_registry_suggestions(query, generation);
            });
        self.suggestion_timer.replace(Some(timer));
    }

    fn load_suggestions(&self, query: &str) {
        let Some((query, generation)) = self.begin_suggestions(query) else {
            return;
        };
        self.load_registry_suggestions(query, generation);
    }

    fn begin_suggestions(&self, query: &str) -> Option<(String, u64)> {
        let query = query.trim().to_string();
        if query.is_empty() {
            self.close_suggestions();
            return None;
        }
        let generation = self.suggestion_generation.get().wrapping_add(1);
        self.suggestion_generation.set(generation);
        let existing = self
            .rendered
            .borrow()
            .as_ref()
            .map(|snapshot| snapshot.existing.clone())
            .unwrap_or_default();
        let entries = crate::catalog::search_curated(&query);
        self.suggestion_state.replace(SuggestionState {
            entries: entries.clone(),
            existing,
            registry_status: None,
        });
        self.suggestion_limit.set(SUGGESTION_BATCH);
        if entries.is_empty() {
            self.show_suggestion_message(&crate::i18n::tr("Searching the MCP Registry…"), false);
        } else {
            self.render_suggestions();
        }
        Some((query, generation))
    }

    fn load_registry_suggestions(&self, query: String, generation: u64) {
        let page = self.clone();
        #[cfg(test)]
        let fetch = self.registry_fetch.borrow().clone();
        gtk::glib::spawn_future_local(async move {
            let result = gtk::gio::spawn_blocking(move || {
                #[cfg(test)]
                let result = crate::catalog::search_with_registry(&query, |query| {
                    fetch.map_or_else(
                        || crate::catalog::search_registry(query),
                        |fetch| fetch(query),
                    )
                });
                #[cfg(not(test))]
                let result = crate::catalog::search(&query);
                let registry = crate::registry::load()?;
                let existing = registry
                    .servers
                    .into_iter()
                    .flat_map(|server| crate::catalog::installed_server_identities(&server))
                    .collect::<HashSet<_>>();
                Ok::<_, String>(SuggestionState {
                    entries: result.entries,
                    existing,
                    registry_status: Some(result.registry_status),
                })
            })
            .await;
            #[cfg(test)]
            page.completed_suggestions
                .set(page.completed_suggestions.get() + 1);
            if generation != page.suggestion_generation.get() {
                return;
            }
            match result {
                Ok(Ok(state)) => {
                    page.suggestion_state.replace(state);
                    page.suggestion_limit.set(SUGGESTION_BATCH);
                    page.render_suggestions();
                }
                Ok(Err(error)) if page.suggestion_state.borrow().entries.is_empty() => {
                    page.show_suggestion_message(&error, true)
                }
                Err(_) if page.suggestion_state.borrow().entries.is_empty() => page
                    .show_suggestion_message(
                        &crate::i18n::tr("The catalog search stopped unexpectedly."),
                        true,
                    ),
                Ok(Err(_)) | Err(_) => {}
            }
        });
    }

    fn show_suggestion_message(&self, message: &str, error: bool) {
        while let Some(child) = self.suggestion_list.first_child() {
            self.suggestion_list.remove(&child);
        }
        let label = gtk::Label::builder()
            .label(message)
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .wrap(true)
            .css_classes(if error {
                vec!["toolport-suggestion-message", "error"]
            } else {
                vec!["toolport-suggestion-message", "toolport-muted"]
            })
            .build();
        self.suggestion_list.append(&label);
        self.open_suggestions();
    }

    fn open_suggestions(&self) {
        self.suggestion_popover
            .set_width_request(self.search.width().clamp(360, 520));
        self.suggestion_popover.popup();
        self.search.grab_focus();
    }

    fn render_suggestions(&self) {
        while let Some(child) = self.suggestion_list.first_child() {
            self.suggestion_list.remove(&child);
        }
        let state = self.suggestion_state.borrow().clone();
        if let Some(notice) = state
            .registry_status
            .and_then(crate::catalog::RegistryStatus::notice)
        {
            self.suggestion_list.append(
                &gtk::Label::builder()
                    .label(notice)
                    .xalign(0.0)
                    .wrap(true)
                    .css_classes(["toolport-suggestion-message", "error"])
                    .build(),
            );
            let retry = l10n::button("Try again");
            retry.add_css_class("flat");
            retry.set_halign(gtk::Align::Start);
            let page = self.clone();
            retry.connect_clicked(move |_| {
                page.cancel_suggestion_timer();
                page.load_suggestions(page.search.text().as_str());
            });
            self.suggestion_list.append(&retry);
        }
        if state.entries.is_empty() {
            if state
                .registry_status
                .and_then(crate::catalog::RegistryStatus::notice)
                .is_some()
            {
                self.open_suggestions();
                return;
            }
            self.show_suggestion_message(
                &crate::i18n::tr("No trusted matches. Try a vendor, capability, or category."),
                false,
            );
            return;
        }
        let limit = self.suggestion_limit.get().min(state.entries.len());
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        heading.append(&{
            let widget = gtk::Label::builder()
                .label(crate::i18n::tr("Best matches"))
                .halign(gtk::Align::Start)
                .hexpand(true)
                .css_classes(["heading"])
                .build();
            l10n::bind_label(&widget, "Best matches");
            widget
        });
        heading.append(&{
            let widget = gtk::Label::builder()
                .label("")
                .css_classes(["caption", "toolport-muted"])
                .build();
            l10n::bind_formatted_label(
                &widget,
                "Showing {value0} of {value1}",
                &[
                    ("value0", &format!("{}", limit)),
                    ("value1", &format!("{}", state.entries.len())),
                ],
            );
            widget
        });
        heading.add_css_class("toolport-suggestion-heading");
        self.suggestion_list.append(&heading);
        for entry in state.entries.into_iter().take(limit) {
            self.suggestion_list
                .append(&suggestion_row(entry, &state.existing, self.clone()));
        }
        if limit < self.suggestion_state.borrow().entries.len() {
            let more = l10n::button("Show 4 more");
            more.add_css_class("toolport-suggestion-more");
            let page = self.clone();
            more.connect_clicked(move |_| {
                page.suggestion_limit
                    .set(page.suggestion_limit.get() + SUGGESTION_BATCH);
                page.render_suggestions();
            });
            self.suggestion_list.append(&more);
        }
        self.open_suggestions();
    }

    fn load_popular(&self) {
        let generation = self.request_generation.get().wrapping_add(1);
        self.request_generation.set(generation);
        if self.list.first_child().is_none() {
            self.list.append(&super::skeleton_rows(crate::i18n::msg(
                "Loading curated servers…",
            )));
        }
        self.feedback.set_label("");
        self.feedback.remove_css_class("error");
        self.feedback.remove_css_class("success");
        self.feedback.set_visible(false);
        let page = self.clone();
        gtk::glib::spawn_future_local(async move {
            let result = gtk::gio::spawn_blocking(move || {
                let entries = crate::catalog::popular();
                let registry = crate::registry::load()?;
                let existing = registry
                    .servers
                    .iter()
                    .flat_map(crate::catalog::installed_server_identities)
                    .collect();
                Ok::<_, String>((entries, existing))
            })
            .await;
            if generation != page.request_generation.get() {
                return;
            }
            match result {
                Ok(Ok((entries, existing))) => page.render(entries, existing),
                Ok(Err(error)) => page.show_error(&error),
                Err(_) => {
                    page.show_error(&crate::i18n::tr("the catalog search stopped unexpectedly"))
                }
            }
        });
    }

    fn render(&self, entries: Vec<crate::catalog::CatalogEntry>, existing: HashSet<String>) {
        let snapshot = CatalogSnapshot {
            entries: entries.clone(),
            existing: existing.clone(),
        };
        let unchanged = self.rendered.borrow().as_ref() == Some(&snapshot);
        self.rendered.replace(Some(snapshot));
        if let Some(notice) = self.pending_notice.borrow_mut().take() {
            self.show_success(&notice);
        } else {
            self.feedback.set_visible(false);
        }
        l10n::bind_formatted_label(
            &self.server_count,
            "{value0} available",
            &[("value0", &format!("{}", entries.len()))],
        );
        if unchanged {
            return;
        }
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        if entries.is_empty() {
            let card = super::state_card(
                "edit-find-symbolic",
                crate::i18n::msg("No matching servers"),
                crate::i18n::msg("Try a broader name or capability."),
                false,
            );
            let search = self.search.clone();
            let page = self.clone();
            super::state_action(&card, crate::i18n::msg("Clear search"), move || {
                search.set_text("");
                page.load_popular();
            });
            self.list.append(&card);
            return;
        }
        // One row group, like React's catalog list (spec 9).
        let rows = super::row_group();
        for entry in entries {
            rows.append(&catalog_card(entry, &existing, self.clone()));
        }
        self.list.append(&rows);
    }

    fn show_error(&self, error: &str) {
        // A refresh that fails after a load (say, the reread after an add) keeps
        // the loaded catalog and reports the failure inline.
        let keep_list = self.rendered.borrow().is_some();
        if !keep_list {
            while let Some(child) = self.list.first_child() {
                self.list.remove(&child);
            }
            let page = self.clone();
            self.list.append(&super::error_callout(
                crate::i18n::msg("Catalog couldn't load"),
                error,
                move || page.load_popular(),
            ));
        }
        if let Some(notice) = self.pending_notice.borrow_mut().take() {
            // The add itself succeeded; say so even though the reread failed.
            super::show_toast(&self.list, &notice);
        }
        // Cancel any success timer first. Otherwise a confirmation shown moments
        // ago fires its four-second hide and takes this error off screen with it.
        if let Some(timer) = self.feedback_timer.borrow_mut().take() {
            timer.remove();
        }
        l10n::bind_formatted_label(
            &self.feedback,
            "Could not load the catalog: {value0}",
            &[("value0", error)],
        );
        self.feedback.remove_css_class("success");
        self.feedback.add_css_class("error");
        // The callout carries the error on a first load; otherwise this line does.
        self.feedback.set_visible(keep_list);
    }

    fn show_success(&self, message: &str) {
        if super::show_toast(&self.list, message) {
            self.feedback.set_visible(false);
            return;
        }
        if let Some(timer) = self.feedback_timer.borrow_mut().take() {
            timer.remove();
        }
        self.feedback.set_label(message);
        self.feedback.remove_css_class("error");
        self.feedback.add_css_class("success");
        self.feedback.set_visible(true);
        let feedback = self.feedback.clone();
        let timer_slot = self.feedback_timer.clone();
        let timer =
            gtk::glib::timeout_add_local_once(std::time::Duration::from_secs(4), move || {
                feedback.set_visible(false);
                timer_slot.borrow_mut().take();
            });
        self.feedback_timer.replace(Some(timer));
    }
}

fn suggestion_row(
    entry: crate::catalog::CatalogEntry,
    existing: &HashSet<String>,
    page: CatalogPage,
) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.add_css_class("toolport-suggestion-row");
    row.append(&super::branding::server_logo(&entry.name, &entry.transport));
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 2);
    copy.set_hexpand(true);
    copy.append(
        &gtk::Label::builder()
            .label(&entry.name)
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .max_width_chars(32)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["heading"])
            .build(),
    );
    let detail = if entry.source == "curated" {
        crate::i18n::trf(
            "Toolport verified · {value0}",
            &[("value0", &entry.description.to_string())],
        )
    } else if let Some(publisher) = entry.publisher.as_deref() {
        crate::i18n::trf(
            "MCP Registry · {value0} · {value1}",
            &[
                ("value0", publisher),
                ("value1", &entry.description.to_string()),
            ],
        )
    } else {
        crate::i18n::trf(
            "MCP Registry · {value0}",
            &[("value0", &entry.description.to_string())],
        )
    };
    copy.append(
        &gtk::Label::builder()
            .label(detail)
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .max_width_chars(52)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .lines(1)
            .css_classes(["caption", "toolport-muted"])
            .build(),
    );
    row.append(&copy);

    if crate::catalog::installed_entry_identity(&entry)
        .is_some_and(|identity| existing.contains(&identity))
    {
        let added = l10n::label("Added");
        added.set_size_request(72, -1);
        added.set_valign(gtk::Align::Center);
        added.set_xalign(0.5);
        added.add_css_class("toolport-catalog-added");
        row.append(&added);
    } else {
        let add = l10n::button("Add");
        add.set_size_request(72, -1);
        add.set_valign(gtk::Align::Center);
        add.add_css_class("toolport-secondary-action");
        add.add_css_class("toolport-catalog-action");
        let entry_for_add = entry.clone();
        add.connect_clicked(move |button| {
            let entry = entry_for_add.clone();
            if let Some(hint) = entry.url_hint.as_deref() {
                configure_self_hosted(&entry, hint, &page);
                return;
            }
            button.set_sensitive(false);
            let name = entry.name.clone();
            let page = page.clone();
            gtk::glib::spawn_future_local(async move {
                let result = gtk::gio::spawn_blocking(move || {
                    crate::registry_controller::add_catalog_entry(entry)
                })
                .await;
                match result {
                    Ok(Ok(registry)) => {
                        open_added_setup(&registry, &page);
                        page.pending_notice.replace(Some(crate::i18n::trf(
                            "Added {value0}. Check its status under Servers.",
                            &[("value0", &name.to_string())],
                        )));
                        page.search.set_text("");
                        page.refresh();
                    }
                    Ok(Err(error)) => page.show_suggestion_message(&error, true),
                    Err(_) => page.show_suggestion_message(
                        &crate::i18n::tr("The add operation stopped unexpectedly."),
                        true,
                    ),
                }
            });
        });
        row.append(&add);
    }
    row
}

/// Self-hosted catalog entries carry a `url_hint` and no URL, because the
/// endpoint is the user's own instance. Adding one directly would write an http
/// server with neither a command nor a URL, which can never connect, so the Add
/// button opens the prefilled Add server editor instead and the hint becomes
/// the URL placeholder. Catalog refreshes when the editor closes so a saved
/// server flips the row to Added.
fn configure_self_hosted(entry: &crate::catalog::CatalogEntry, hint: &str, page: &CatalogPage) {
    let view = super::state::ServerView {
        origin_label: "Personal".into(),
        id: String::new(),
        name: entry.name.clone(),
        transport: super::state::transport_label(&entry.transport).to_string(),
        transport_id: entry.transport.clone(),
        command: entry.command.clone(),
        args: entry.args.clone(),
        launch: entry.launch.clone(),
        url: None,
        cwd: None,
        inherit_env: false,
        hide_prompts: false,
        prefer_modern: false,
        secret_references: Default::default(),
        secret_keys: entry.env_keys.clone(),
        plain_env: Vec::new(),
        client_credentials: None,
        enabled: false,
        requires_review: false,
        team_route_removed: false,
        team_managed: false,
        probe_fingerprint: 0,
    };
    let editor =
        super::open_server_editor_prefilled(Some(view), None, page.server_page.clone(), Some(hint));
    if let Some(editor) = editor {
        let page = page.clone();
        editor.connect_destroy(move |_| page.refresh());
    }
}

fn catalog_card(
    entry: crate::catalog::CatalogEntry,
    existing: &HashSet<String>,
    page: CatalogPage,
) -> gtk::Box {
    let card = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    card.add_css_class("toolport-card");
    let icon = super::branding::server_logo(&entry.name, &entry.transport);
    icon.set_valign(gtk::Align::Center);
    card.append(&icon);
    let copy = gtk::Box::new(gtk::Orientation::Vertical, 3);
    copy.set_hexpand(true);
    copy.append(
        &gtk::Label::builder()
            .label(&entry.name)
            .halign(gtk::Align::Start)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .tooltip_text(&entry.name)
            .css_classes(["heading"])
            .build(),
    );
    copy.append(
        &gtk::Label::builder()
            .label(&entry.description)
            .halign(gtk::Align::Fill)
            .xalign(0.0)
            .wrap(true)
            .lines(2)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["toolport-muted"])
            .build(),
    );
    // Provenance tier, like the shipping catalog: who stands behind the entry.
    let provenance = match entry.source.as_str() {
        "curated" => crate::i18n::tr("Toolport verified").to_string(),
        "registry" => match entry.publisher.as_deref() {
            Some(publisher) => {
                crate::i18n::trf("MCP Registry · {value0}", &[("value0", publisher)])
            }
            None => crate::i18n::tr("MCP Registry").to_string(),
        },
        _ => crate::i18n::tr("Your pick").to_string(),
    };
    let metadata = [
        Some(provenance.as_str()),
        (!entry.category.is_empty()).then_some(entry.category.as_str()),
        Some(entry.transport.as_str()),
        (!entry.env_keys.is_empty()).then_some("credentials"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    copy.append(
        &gtk::Label::builder()
            .label(metadata)
            .halign(gtk::Align::Fill)
            .xalign(0.0)
            .wrap(true)
            .css_classes(["caption", "toolport-muted"])
            .build(),
    );
    card.append(&copy);

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_valign(gtk::Align::Center);
    actions.set_halign(gtk::Align::End);
    if let Some(homepage) = entry.homepage.clone() {
        let docs = gtk::Button::builder()
            .icon_name("help-browser-symbolic")
            .tooltip_text(crate::i18n::trf(
                "Open docs: {value0}",
                &[("value0", &homepage.to_string())],
            ))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        docs.connect_clicked(move |_| {
            // Catalog homepages come from registry data; only validated web
            // URLs reach the browser.
            let _ = crate::oauth::open_web_url(&homepage);
        });
        actions.append(&docs);
    } else {
        let docs_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        docs_spacer.set_size_request(32, -1);
        actions.append(&docs_spacer);
    }

    let action_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    action_slot.set_size_request(72, -1);
    if crate::catalog::installed_entry_identity(&entry)
        .is_some_and(|identity| existing.contains(&identity))
    {
        let added = l10n::label("Added");
        added.set_valign(gtk::Align::Center);
        added.set_size_request(72, -1);
        added.set_xalign(0.5);
        added.add_css_class("toolport-catalog-added");
        action_slot.append(&added);
    } else {
        let add = l10n::button("Add");
        add.add_css_class("toolport-secondary-action");
        add.add_css_class("toolport-catalog-action");
        add.set_valign(gtk::Align::Center);
        add.set_size_request(72, -1);
        let entry_for_add = entry.clone();
        add.connect_clicked(move |button| {
            let entry = entry_for_add.clone();
            if let Some(hint) = entry.url_hint.as_deref() {
                // The panel would otherwise stay open behind the modal editor.
                page.close_suggestions();
                configure_self_hosted(&entry, hint, &page);
                return;
            }
            button.set_sensitive(false);
            let name = entry.name.clone();
            let button = button.clone();
            let page = page.clone();
            gtk::glib::spawn_future_local(async move {
                let result = gtk::gio::spawn_blocking(move || {
                    crate::registry_controller::add_catalog_entry(entry)
                })
                .await;
                button.set_sensitive(true);
                match result {
                    Ok(Ok(registry)) => {
                        open_added_setup(&registry, &page);
                        page.pending_notice.replace(Some(crate::i18n::trf(
                            "Added {value0}. Check its status under Servers.",
                            &[("value0", &name.to_string())],
                        )));
                        page.refresh();
                    }
                    Ok(Err(error)) => page.show_suggestion_message(&error, true),
                    Err(_) => page.show_suggestion_message(
                        &crate::i18n::tr("the add operation stopped unexpectedly"),
                        true,
                    ),
                }
            });
        });
        action_slot.append(&add);
    }
    actions.append(&action_slot);
    card.append(&actions);
    card
}

/// Catalog entries with argument inputs open the saved editor immediately so
/// their vaulted and plain values can be entered before enabling the server.
fn open_added_setup(registry: &crate::registry::Registry, page: &CatalogPage) {
    let Some(last) = registry.servers.last() else {
        return;
    };
    if !last
        .launch
        .as_ref()
        .is_some_and(|launch| !launch.inputs.is_empty())
    {
        return;
    }
    let id = last.id.clone();
    let view = super::state::RegistrySnapshot::from_registry(registry.clone())
        .servers
        .into_iter()
        .find(|server| server.id == id);
    if let Some(view) = view {
        let _ = super::open_server_editor_prefilled(
            Some(view),
            Some(id),
            page.server_page.clone(),
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(widget: &impl IsA<gtk::Widget>) -> Vec<String> {
        let widget = widget.as_ref();
        let mut result = Vec::new();
        if let Some(label) = widget.downcast_ref::<gtk::Label>() {
            result.push(label.text().to_string());
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            result.extend(labels(&current));
            child = current.next_sibling();
        }
        result
    }

    fn wait_until(ready: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "GTK async state did not settle"
            );
            gtk::glib::MainContext::default().iteration(false);
            std::thread::yield_now();
        }
    }

    #[test]
    #[ignore = "requires an isolated GTK desktop; run in omabox"]
    fn b6_failed_reread_keeps_the_loaded_catalog() {
        adw::init().unwrap();
        let _data = crate::registry::DataDirTestEnv::new("catalog-reread");
        let app = adw::Application::builder()
            .application_id("com.tsout.Toolport.CatalogRereadFixture")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk::gio::Cancellable>).unwrap();
        let (_, server_page, _) =
            super::super::build_content(&app, crate::approval_broker::start_native());
        let page = CatalogPage::new(server_page);
        // Nothing loaded: the callout replaces the list.
        page.show_error("first load failed");
        assert!(page
            .list
            .first_child()
            .unwrap()
            .has_css_class("toolport-error-callout"));
        let entries: Vec<_> = crate::catalog::popular().into_iter().take(3).collect();
        let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
        page.render(entries, HashSet::new());
        page.pending_notice.replace(Some("Added fixture.".into()));
        page.show_error("registry unreadable");
        let shown = labels(&page.list);
        for name in &names {
            assert!(shown.contains(name), "{name} must stay listed");
        }
        assert!(!page
            .list
            .first_child()
            .unwrap()
            .has_css_class("toolport-error-callout"));
        assert!(page.feedback.is_visible());
        assert!(page.feedback.text().contains("registry unreadable"));
        assert!(page.pending_notice.borrow().is_none());
    }

    /// The first row's Add button, not the Try again button above the rows.
    fn first_add_button(widget: &gtk::Widget) -> Option<gtk::Button> {
        if let Some(button) = widget.downcast_ref::<gtk::Button>() {
            if button.has_css_class("toolport-catalog-action") {
                return Some(button.clone());
            }
        }
        let mut child = widget.first_child();
        while let Some(current) = child {
            if let Some(button) = first_add_button(&current) {
                return Some(button);
            }
            child = current.next_sibling();
        }
        None
    }

    /// Only the catalog is mounted. No broker, registry load or probes run.
    fn catalog_only(app: &adw::Application) -> CatalogPage {
        CatalogPage::new(super::super::ServerPage {
            details: Default::default(),
            app: app.clone(),
            share_requests: Default::default(),
            server_count: gtk::Label::new(None),
            section_title: gtk::Label::new(None),
            posture: gtk::Label::new(None),
            search: gtk::SearchEntry::new(),
            feedback: gtk::Label::new(None),
            list: gtk::Box::new(gtk::Orientation::Vertical, 0),
            last_snapshot: Default::default(),
            feedback_timer: Default::default(),
            health_rows: Default::default(),
            rows: Default::default(),
            no_matches: Default::default(),
            off_heading: Default::default(),
            health: Default::default(),
            registry_reload: Default::default(),
        })
    }

    #[test]
    #[ignore = "requires an isolated GTK desktop; run in omabox"]
    fn escape_closes_the_suggestions_and_then_clears_the_search() {
        adw::init().unwrap();
        let app = adw::Application::builder()
            .application_id("com.tsout.Toolport.CatalogEscapeFixture")
            .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gtk::gio::Cancellable>).unwrap();
        let _data = crate::registry::DataDirTestEnv::new("catalog-escape");
        let page = catalog_only(&app);
        page.registry_fetch.replace(Some(std::sync::Arc::new(|_| {
            Err(crate::catalog::RegistryStatus::Unavailable)
        })));
        let window = adw::ApplicationWindow::builder()
            .application(&app)
            .default_width(1000)
            .default_height(720)
            .content(&page.root)
            .build();
        window.present();
        let open = |page: &CatalogPage| {
            page.search.set_text("github");
            page.load_suggestions("github");
            wait_until(|| page.suggestion_popover.is_visible());
        };

        // Real Escape key presses through the X server, so the key travels
        // GTK's whole event path (window, popover capture, focused widget).
        let press_escape = || {
            let status = std::process::Command::new("xdotool")
                .args(["key", "--clearmodifiers", "Escape"])
                .status()
                .expect("xdotool runs (install it next to xvfb)");
            assert!(status.success(), "xdotool key Escape failed");
        };
        wait_until(|| window.is_active());
        // Focus sits on the widget or, for the search field, its inner text.
        let focus_on = |widget: &gtk::Widget| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let inside = |widget: &gtk::Widget| {
                gtk::prelude::GtkWindowExt::focus(&window)
                    .is_some_and(|focus| &focus == widget || focus.is_ancestor(widget))
            };
            while !inside(widget) {
                let focus = gtk::prelude::GtkWindowExt::focus(&window);
                assert!(
                    std::time::Instant::now() < deadline,
                    "focus is on {:?} {:?}, not {}",
                    focus.as_ref().map(|w| w.type_().name()),
                    focus.as_ref().map(|w| w.css_classes()),
                    widget.type_().name()
                );
                gtk::glib::MainContext::default().iteration(false);
            }
        };

        // Escape in the search field closes the list and keeps the text.
        open(&page);
        focus_on(page.search.upcast_ref());
        press_escape();
        wait_until(|| !page.suggestion_popover.is_visible());
        assert_eq!(page.search.text(), "github");
        focus_on(page.search.upcast_ref());

        // Escape with focus on an Add button inside the list closes the list,
        // puts focus back on the search field and keeps the text.
        open(&page);
        let add = first_add_button(page.suggestion_list.upcast_ref())
            .expect("the suggestion list has an Add button");
        assert!(add.grab_focus());
        focus_on(add.upcast_ref());
        press_escape();
        wait_until(|| !page.suggestion_popover.is_visible());
        focus_on(page.search.upcast_ref());
        assert_eq!(page.search.text(), "github");

        // With the list closed, a second Escape clears the search.
        press_escape();
        wait_until(|| page.search.text().is_empty());
        assert!(!page.suggestion_popover.is_visible());
        focus_on(page.search.upcast_ref());
        window.close();
    }

    #[test]
    #[ignore = "requires an isolated GTK desktop; run in omabox"]
    fn catalog_outage_and_installed_states() {
        adw::init().unwrap();
        let app = adw::Application::builder()
            .application_id("com.tsout.Toolport.CatalogFixture")
            .build();
        app.register(None::<&gtk::gio::Cancellable>).unwrap();
        let page = catalog_only(&app);
        let window = adw::ApplicationWindow::builder()
            .application(&app)
            .title("Toolport catalog fixture")
            .default_width(1000)
            .default_height(720)
            .content(&page.root)
            .build();
        window.add_css_class("toolport-native");
        let theme = super::super::theme::ThemeController::new();
        theme.attach(&window);
        let _data = crate::registry::DataDirTestEnv::new("catalog-desktop");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        page.registry_fetch
            .replace(Some(std::sync::Arc::new(move |_| {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Err(crate::catalog::RegistryStatus::Unavailable)
            })));
        page.search.set_search_delay(0);
        let entries: Vec<_> = crate::catalog::popular()
            .into_iter()
            .filter(|entry| matches!(entry.name.as_str(), "GitHub" | "Memory" | "Redis"))
            .collect();
        let installed = entries.iter().find(|entry| entry.name == "GitHub").unwrap();
        let identity = crate::catalog::server_identity(
            "http",
            None,
            &[],
            Some("HTTPS://API.GITHUBCOPILOT.COM:443/mcp/?token=fixture-only"),
        )
        .unwrap();
        assert_eq!(
            crate::catalog::entry_identity(installed).as_deref(),
            Some(identity.as_str())
        );
        for (state, existing) in [
            ("normal", HashSet::new()),
            ("outage", HashSet::new()),
            ("installed", HashSet::from([identity])),
        ] {
            page.render(entries.clone(), existing);
            if state == "normal" {
                window.present();
            }
            assert_eq!(
                labels(&page.list)
                    .iter()
                    .filter(|label| *label == "Added")
                    .count(),
                usize::from(state == "installed")
            );
            assert!(!page.feedback.is_visible());
            let main_loop = gtk::glib::MainLoop::new(None, false);
            let ready = Rc::new(Cell::new(false));
            let prepared = ready.clone();
            let fixture_page = page.clone();
            // Apply each state on GTK's main loop after the window is mapped.
            gtk::glib::idle_add_local_once(move || {
                fixture_page
                    .search
                    .set_text(if state == "outage" { "github" } else { "" });
                fixture_page
                    .search
                    .emit_by_name::<()>("search-changed", &[]);
                prepared.set(true);
            });
            let frames = Rc::new(Cell::new(0));
            let observed_frames = frames.clone();
            let finished = main_loop.clone();
            let drawn_page = page.clone();
            window.add_tick_callback(move |_, _| {
                if !ready.get()
                    || (state == "outage"
                        && (!drawn_page.suggestion_popover.is_visible()
                            || drawn_page.suggestion_state.borrow().registry_status
                                != Some(crate::catalog::RegistryStatus::Unavailable)))
                {
                    return gtk::glib::ControlFlow::Continue;
                }
                frames.set(frames.get() + 1);
                if frames.get() >= 2 {
                    finished.quit();
                    gtk::glib::ControlFlow::Break
                } else {
                    gtk::glib::ControlFlow::Continue
                }
            });
            let deadline = main_loop.clone();
            let timer =
                gtk::glib::timeout_add_local_once(std::time::Duration::from_secs(5), move || {
                    deadline.quit()
                });
            main_loop.run();
            assert!(observed_frames.get() >= 2,
                "GTK fixture {state} did not draw within five seconds: query={}, status={:?}, labels={:?}",
                page.search.text(), page.suggestion_state.borrow().registry_status, labels(&page.suggestion_list));
            timer.remove();
            assert!(page.root.width() > 0);
            if state == "outage" {
                assert!(page.suggestion_popover.is_visible());
                assert!(labels(&page.suggestion_list)
                    .iter()
                    .any(|label| label == "Try again"));
                assert!(labels(&page.suggestion_list)
                    .iter()
                    .any(|label| label.contains("curated matches only")));
                assert!(labels(&page.suggestion_list)
                    .iter()
                    .any(|label| label == "GitHub"));
            }
            if let Ok(output) = std::env::var("P22_SCREENSHOT_DIR") {
                std::fs::create_dir_all(&output).unwrap();
                // Include GTK's separate popover surface in the isolated desktop
                // capture. Widget snapshots omit that surface.
                let output = std::path::Path::new(&output).join(format!("catalog-gtk-{state}.png"));
                assert!(std::process::Command::new("timeout")
                    .arg("10")
                    .arg("grim")
                    .arg(output)
                    .status()
                    .unwrap()
                    .success());
            }
            if state == "outage" {
                let retry = page
                    .suggestion_list
                    .first_child()
                    .unwrap()
                    .next_sibling()
                    .unwrap()
                    .downcast::<gtk::Button>()
                    .unwrap();
                let before = calls.load(std::sync::atomic::Ordering::SeqCst);
                retry.emit_clicked();
                wait_until(|| {
                    page.suggestion_state.borrow().registry_status
                        == Some(crate::catalog::RegistryStatus::Unavailable)
                });
                assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), before + 1);
            }
        }
        for status in [
            crate::catalog::RegistryStatus::Unavailable,
            crate::catalog::RegistryStatus::TimedOut,
        ] {
            page.suggestion_state.replace(SuggestionState {
                entries: entries.clone(),
                existing: HashSet::new(),
                registry_status: Some(status),
            });
            page.render_suggestions();
            assert!(labels(&page.suggestion_list)
                .iter()
                .any(|label| label.contains("curated matches only")));
            assert!(labels(&page.suggestion_list)
                .iter()
                .any(|label| label == "GitHub"));
            page.suggestion_state.borrow_mut().entries.clear();
            page.render_suggestions();
            assert!(labels(&page.suggestion_list)
                .iter()
                .any(|label| label.contains("curated matches only")));
            assert!(!labels(&page.suggestion_list)
                .iter()
                .any(|label| label.contains("No trusted matches")));
        }
        page.close_suggestions();
        // The old worker completes after the new generation has rendered.
        let (release, stalled) = std::sync::mpsc::channel();
        let stalled = std::sync::Mutex::new(stalled);
        let (started, waiting) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        page.registry_fetch
            .replace(Some(std::sync::Arc::new(move |query| {
                if query == "old" {
                    started.send(()).unwrap();
                    stalled.lock().unwrap().recv().unwrap();
                    finished.send(()).unwrap();
                    Err(crate::catalog::RegistryStatus::Unavailable)
                } else {
                    Err(crate::catalog::RegistryStatus::TimedOut)
                }
            })));
        let completed = page.completed_suggestions.get();
        page.load_suggestions("old");
        wait_until(|| waiting.try_recv().is_ok());
        page.load_suggestions("github");
        wait_until(|| {
            page.suggestion_state.borrow().registry_status
                == Some(crate::catalog::RegistryStatus::TimedOut)
        });
        release.send(()).unwrap();
        done.recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        wait_until(|| page.completed_suggestions.get() == completed + 2);
        assert_eq!(
            page.suggestion_state.borrow().registry_status,
            Some(crate::catalog::RegistryStatus::TimedOut)
        );
        assert!(labels(&page.suggestion_list)
            .iter()
            .any(|label| label.contains("took too long")));
        page.close_suggestions();
        window.close();
    }
}
