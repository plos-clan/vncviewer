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
    preview: Option<String>,
}

#[derive(Default)]
pub(super) enum Editor {
    #[default]
    Idle,
    Pending(Id, ImeEvent),
    Active(Draft),
}

impl Editor {
    pub(super) fn begin(&mut self, ui: &Ui) -> bool {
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
                preview: None,
            };
            *self = Self::Active(draft);
        }
        ui.input_mut(|i| i.events.push(Event::Ime(ime)));
    }

    pub(super) fn edit_field(
        &mut self,
        ui: &mut Ui,
        kind: Field<'_>,
        value: &mut String,
    ) -> Response {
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
                draft.preview.get_or_insert_with(|| value.clone())
            }
            _ => value,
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
        if let Event::Ime(ImeEvent::Preedit {
            text,
            active_range_chars,
        }) = event
        {
            self.cleared = text.is_empty();
            let preedit = ImeEvent::Preedit {
                text: mem::take(text),
                active_range_chars: active_range_chars.take(),
            };
            self.preview = (!self.cleared).then_some(preedit);
            return false;
        }
        match event {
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
