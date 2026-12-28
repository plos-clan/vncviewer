use std::mem;

use egui::text_edit::TextEditState;
use egui::{Event, Id, ImeEvent, Key, Response, TextEdit, Ui};

pub(super) enum Field<'a> {
    Name(&'a str),
    Address,
    Port,
    Username,
    Password,
}

pub(super) struct Draft {
    owner: Id,
    original: TextEditState,
    preview: String,
}

#[derive(Default)]
pub(super) enum Editor {
    #[default]
    Idle,
    Pending(Id, ImeEvent),
    Active(Draft),
}

#[derive(Default)]
struct Batch {
    preview: Option<ImeEvent>,
    editing: bool,
    interrupted: bool,
    cleared: bool,
    committed: bool,
}

impl Batch {
    fn retain(&mut self, event: &mut Event) -> bool {
        match event {
            Event::Ime(ImeEvent::Preedit {
                text,
                active_range_chars,
            }) => {
                self.cleared = text.is_empty();
                self.preview = (!self.cleared).then(|| ImeEvent::Preedit {
                    text: mem::take(text),
                    active_range_chars: active_range_chars.take(),
                });
                return false;
            }
            Event::Ime(ImeEvent::Commit(text)) => {
                self.cleared = text.is_empty();
                self.committed |= !self.cleared;
                self.editing |= self.committed;
                self.preview = None;
                return !self.interrupted && !text.is_empty();
            }
            Event::WindowFocused(false) | Event::PointerButton { pressed: true, .. } => {
                self.interrupted = true;
            }
            Event::Key { pressed: true, .. } => self.editing = true,
            Event::Ime(ImeEvent::DeleteSurrounding { .. }) => self.editing = true,
            Event::Text(_) | Event::Paste(_) | Event::Cut => self.editing = true,
            _ => {}
        }
        true
    }
}

impl Editor {
    pub fn begin(&mut self, ui: &Ui) -> bool {
        let owner = ui.memory(|m| m.focused());
        let mut batch = Batch::default();
        ui.input_mut(|i| i.events.retain_mut(|event| batch.retain(event)));
        let previous = mem::take(self);
        let active = match &previous {
            Self::Idle if batch.preview.is_none() && !batch.committed => return false,
            Self::Idle => None,
            Self::Pending(id, _) => Some(*id),
            Self::Active(draft) => Some(draft.owner),
        };
        let switched = active.is_some() && active != owner;
        let interrupted = switched || batch.interrupted || !ui.input(|i| i.focused);
        ui.input_mut(|input| {
            input.events.retain(|event| match event {
                Event::Key { key, .. } => *key != Key::Enter,
                Event::Ime(_) => !switched,
                _ => true,
            });
        });
        let reset = interrupted || batch.editing || batch.cleared;
        match previous {
            Self::Active(draft) if reset => draft.original.store(ui.ctx(), draft.owner),
            Self::Active(draft) => *self = Self::Active(draft),
            Self::Pending(_, ime) if !reset => {
                batch.preview.get_or_insert(ime);
            }
            _ => {}
        }
        if reset {
            ui.ctx().request_repaint();
        }
        if interrupted {
            return true;
        }
        if let (Some(id), Some(ime)) = (owner, batch.preview) {
            if batch.editing {
                *self = Self::Pending(id, ime);
            } else {
                self.preview(ui, id, ime);
            }
        }
        true
    }

    fn preview(&mut self, ui: &Ui, id: Id, ime: ImeEvent) {
        if !matches!(self, Self::Active(_)) {
            let original = TextEditState::load(ui.ctx(), id).unwrap_or_default();
            let mut temporary = TextEditState::default();
            temporary.cursor = original.cursor;
            temporary.store(ui.ctx(), id);
            let draft = Draft {
                owner: id,
                original,
                preview: String::new(),
            };
            *self = Self::Active(draft);
        }
        ui.input_mut(|i| i.events.push(Event::Ime(ime)));
    }

    pub fn field(&mut self, ui: &mut Ui, kind: Field<'_>, buf: &mut String) -> Response {
        let (title, hint) = match kind {
            Field::Name(hint) => ("Name", hint),
            Field::Address => ("Address", ""),
            Field::Port => ("Port", "Port"),
            Field::Username => ("Username", ""),
            Field::Password => ("Password", ""),
        };
        let id = ui.make_persistent_id(title);
        let text = match self {
            Self::Active(draft) if draft.owner == id => {
                if draft.preview.is_empty() {
                    draft.preview.clone_from(buf);
                }
                &mut draft.preview
            }
            _ => buf,
        };
        let label = ui.label(title);
        let size = [ui.available_width(), ui.spacing().interact_size.y];
        let edit = TextEdit::singleline(text)
            .id(id)
            .password(matches!(kind, Field::Password))
            .hint_text(hint);
        ui.add_sized(size, edit).labelled_by(label.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::text::CCursorRange;
    use egui::{Context, Modifiers, RawInput};

    struct Form {
        ctx: Context,
        editor: Editor,
        text: String,
    }

    impl Form {
        fn selected(text: &str) -> Self {
            let mut form = Self {
                ctx: Context::default(),
                editor: Editor::Idle,
                text: text.into(),
            };
            let mut output = form.ctx.run_ui(RawInput::default(), |ui| {
                let field = form.editor.field(ui, Field::Name(""), &mut form.text);
                field.request_focus();
                let mut state = TextEditState::default();
                let range = CCursorRange::select_all_str(text);
                state.cursor.set_char_range(Some(range));
                state.store(ui.ctx(), field.id);
            });
            output.textures_delta.clear();
            form
        }

        fn type_events(&mut self, events: Vec<Event>) -> bool {
            let input = RawInput {
                events,
                ..Default::default()
            };
            let mut blocked = false;
            let mut output = self.ctx.run_ui(input, |ui| {
                blocked |= self.editor.begin(ui);
                self.editor.field(ui, Field::Name(""), &mut self.text);
            });
            output.textures_delta.clear();
            blocked
        }
    }

    fn preedit(text: &str) -> Event {
        let preview = ImeEvent::Preedit {
            text: text.into(),
            active_range_chars: None,
        };
        Event::Ime(preview)
    }

    #[test]
    fn cancellation_restores_value_and_selection() {
        let mut form = Form::selected("old");
        assert!(form.type_events(vec![preedit("n")]));
        assert!(form.type_events(vec![preedit("ni")]));
        assert_eq!(form.text, "old");
        let Editor::Active(draft) = &form.editor else {
            panic!()
        };
        assert_eq!(draft.preview, "ni");
        assert!(form.type_events(vec![preedit("")]));
        assert_eq!(form.text, "old");
        assert!(!form.type_events(vec![Event::Text("new".into())]));
        assert_eq!(form.text, "new");
    }

    #[test]
    fn commit_precedes_next_draft_and_consumes_enter() {
        let mut form = Form::selected("old");
        form.type_events(vec![preedit("ni")]);
        let enter = Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        let commit = Event::Ime(ImeEvent::Commit("你".into()));
        let events = vec![preedit(""), commit, enter, preedit("h")];
        assert!(form.type_events(events));
        assert_eq!(form.text, "你");
        form.type_events(vec![]);
        let Editor::Active(draft) = &form.editor else {
            panic!()
        };
        assert_eq!(draft.preview, "你h");
        let commit = Event::Ime(ImeEvent::Commit("好".into()));
        form.type_events(vec![preedit(""), commit, preedit("")]);
        assert_eq!(form.text, "你好");
    }

    #[test]
    fn ordinary_edit_before_preedit_survives_focus_loss() {
        let mut form = Form::selected("one");
        form.type_events(vec![Event::Text("two".into()), preedit("x")]);
        form.type_events(vec![]);
        form.type_events(vec![Event::WindowFocused(false)]);
        assert_eq!(form.text, "two");
        assert!(matches!(form.editor, Editor::Idle));
    }
}
