//! Offline safety boundary for literal dictation and interruptible dialogue.
//!
//! This module deliberately has no desktop, audio, model, network, or send
//! adapter. It models the admission and receipt rules that a real adapter must
//! satisfy, so the rules can be tested without treating a synthetic fixture as
//! a device result.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

const MAX_INSERTION_CHARS: usize = 4096;

fn fresh_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

fn safe_insertion(text: &str, field: Field) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= MAX_INSERTION_CHARS
        && text
            .chars()
            .all(|c| !c.is_control() || (field == Field::Multiline && c == '\n'))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DocumentId(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetId {
    pub window: u64,
    pub control: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: usize,
    pub end: usize,
}

impl Selection {
    fn valid(self, len: usize) -> bool {
        self.start <= self.end && self.end <= len
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    SingleLine,
    Multiline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    id: DocumentId,
    text: String,
    target: TargetId,
    selection: Selection,
    revision: u64,
    focused: bool,
    composing: bool,
    permission: Option<Field>,
    safety_epoch: u64,
}

impl Document {
    pub fn new(id: DocumentId, target: TargetId, text: impl Into<String>) -> Self {
        let text = text.into();
        let end = text.chars().count();
        Self {
            id,
            text,
            target,
            selection: Selection { start: end, end },
            revision: 0,
            focused: true,
            composing: false,
            permission: None,
            safety_epoch: fresh_id(),
        }
    }

    pub fn id(&self) -> DocumentId {
        self.id
    }

    pub fn target(&self) -> TargetId {
        self.target
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn set_target(&mut self, target: TargetId) {
        if self.target != target {
            self.target = target;
            self.permission = None;
            self.bump_safety();
        }
    }

    pub fn set_selection(&mut self, selection: Selection) {
        if self.selection != selection {
            self.selection = selection;
            self.bump_safety();
        }
    }

    pub fn set_focused(&mut self, focused: bool) {
        if self.focused != focused {
            self.focused = focused;
            self.bump_safety();
        }
    }

    pub fn set_composing(&mut self, composing: bool) {
        if self.composing != composing {
            self.composing = composing;
            self.bump_safety();
        }
    }

    pub fn set_permission(&mut self, permission: Option<Field>) {
        if self.permission != permission {
            self.permission = permission;
            self.bump_safety();
        }
    }

    pub fn user_edit(&mut self, text: impl Into<String>) {
        self.text = text.into();
        let end = self.len();
        self.selection = Selection { start: end, end };
        self.revision = self.revision.wrapping_add(1);
        self.bump_safety();
    }

    fn bump_safety(&mut self) {
        self.safety_epoch = fresh_id();
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            document: self.id,
            target: self.target,
            revision: self.revision,
            selection: self.selection,
            safety_epoch: self.safety_epoch,
        }
    }

    fn safe_for_input(&self) -> bool {
        self.target.window != 0
            && self.target.control != 0
            && self.focused
            && !self.composing
            && self.permission.is_some()
            && self.selection.valid(self.len())
    }

    fn safe_for_caret(&self) -> bool {
        self.safe_for_input() && self.selection.start == self.selection.end
    }

    fn len(&self) -> usize {
        self.text.chars().count()
    }

    fn replace_selection(
        &mut self,
        replacement: &str,
        controller: u64,
        ticket: u64,
    ) -> EditReceipt {
        let before_revision = self.revision;
        let chars: Vec<char> = self.text.chars().collect();
        let mut next = String::with_capacity(self.text.len() + replacement.len());
        next.extend(chars[..self.selection.start].iter().copied());
        next.push_str(replacement);
        next.extend(chars[self.selection.end..].iter().copied());
        let cursor = self.selection.start + replacement.chars().count();
        self.text = next;
        self.selection = Selection {
            start: cursor,
            end: cursor,
        };
        self.revision = self.revision.wrapping_add(1);
        self.bump_safety();
        EditReceipt {
            controller,
            ticket,
            document: self.id,
            target: self.target,
            before_revision,
            after_revision: self.revision,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Snapshot {
    document: DocumentId,
    target: TargetId,
    revision: u64,
    selection: Selection,
    safety_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DictationTicket {
    id: u64,
    controller: u64,
    original: Snapshot,
    gate: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditReceipt {
    pub controller: u64,
    pub ticket: u64,
    pub document: DocumentId,
    pub target: TargetId,
    pub before_revision: u64,
    pub after_revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reject {
    Stopped,
    MicrophoneOff,
    SelfPlayback,
    Unsettled,
    AlreadySettled,
    Late,
    NotReleased,
    AlreadyReleased,
    Changed,
    UnsafeTranscript,
    AlreadyApplied,
    UnknownDocument,
    ForeignTicket,
}

pub struct LiteralDictation {
    controller: u64,
    next_id: u64,
    gate: u64,
    hold: Hold,
}

#[derive(Clone, Copy)]
enum Hold {
    Pressed,
    Released,
    Applied,
}

impl Default for LiteralDictation {
    fn default() -> Self {
        Self {
            controller: fresh_id(),
            next_id: 0,
            gate: 0,
            hold: Hold::Pressed,
        }
    }
}

impl LiteralDictation {
    /// A new press invalidates pending recognition, even if admission fails.
    pub fn begin(&mut self, document: &Document) -> Result<DictationTicket, Reject> {
        self.next_id = self.next_id.wrapping_add(1);

        if !document.safe_for_caret() {
            return Err(Reject::Changed);
        }

        let ticket = DictationTicket {
            id: self.next_id,
            controller: self.controller,
            original: document.snapshot(),
            gate: self.gate,
        };
        self.hold = Hold::Pressed;
        Ok(ticket)
    }

    /// Cancel on Stop, correction, or loss of the held key or button.
    pub fn stop(&mut self) {
        self.gate = self.gate.wrapping_add(1);
    }

    fn check(&self, ticket: DictationTicket) -> Result<(), Reject> {
        if ticket.controller != self.controller {
            return Err(Reject::ForeignTicket);
        }
        if ticket.gate != self.gate {
            return Err(Reject::Stopped);
        }
        if ticket.id != self.next_id {
            return Err(Reject::Late);
        }
        if let Hold::Applied = self.hold {
            return Err(Reject::AlreadyApplied);
        }
        Ok(())
    }

    pub fn release(&mut self, ticket: DictationTicket) -> Result<(), Reject> {
        self.check(ticket)?;
        if let Hold::Released = self.hold {
            return Err(Reject::AlreadyReleased);
        }
        self.hold = Hold::Released;
        Ok(())
    }

    /// Insert only final text. There is no command parser or submit operation here.
    pub fn complete(
        &mut self,
        ticket: DictationTicket,
        document: &mut Document,
        transcript: &str,
    ) -> Result<EditReceipt, Reject> {
        self.check(ticket)?;
        if let Hold::Pressed = self.hold {
            return Err(Reject::NotReleased);
        }
        if document.snapshot() != ticket.original || !document.safe_for_caret() {
            self.stop();
            return Err(Reject::Changed);
        }
        if !safe_insertion(transcript, Field::SingleLine) {
            return Err(Reject::UnsafeTranscript);
        }

        self.hold = Hold::Applied;
        Ok(document.replace_selection(transcript, self.controller, ticket.id))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioSource {
    Owner,
    Playback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputKind {
    Listening,
    Speech,
    Typed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DialogueEdit {
    document: DocumentId,
    target: TargetId,
    ticket: DialogueTicket,
    epoch: u64,
    replacement: String,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DialogueTicket {
    controller: u64,
    id: u64,
    gate: u64,
    kind: InputKind,
}

impl DialogueTicket {
    pub fn edit(
        self,
        document: &Document,
        replacement: impl Into<String>,
    ) -> Result<DialogueEdit, Reject> {
        if self.kind == InputKind::Listening {
            return Err(Reject::Unsettled);
        }
        Ok(DialogueEdit {
            ticket: self,
            document: document.id,
            target: document.target,
            epoch: document.safety_epoch,
            replacement: replacement.into(),
        })
    }
}

pub struct DialogueController {
    controller: u64,
    next_id: u64,
    gate: u64,
    stopped: bool,
    microphone: bool,
    playback: bool,
    latest: Option<DialogueTicket>,
    applied: bool,
    snapshots: BTreeMap<DocumentId, Snapshot>,
}

impl Default for DialogueController {
    fn default() -> Self {
        Self {
            controller: fresh_id(),
            next_id: 0,
            gate: 0,
            stopped: false,
            microphone: false,
            playback: false,
            latest: None,
            applied: false,
            snapshots: BTreeMap::new(),
        }
    }
}

impl DialogueController {
    pub fn allow_microphone(&mut self, enabled: bool) {
        self.microphone = enabled;
        if !enabled
            && self
                .latest
                .is_some_and(|ticket| ticket.kind != InputKind::Typed)
        {
            self.takeover();
        }
    }

    pub fn allow_playback(&mut self, enabled: bool) {
        self.playback = enabled;
    }

    fn validate_scope(&self, documents: &BTreeMap<DocumentId, Document>) -> Result<(), Reject> {
        if self.snapshots.is_empty() || self.snapshots.len() != documents.len() {
            return Err(Reject::UnknownDocument);
        }
        for (id, document) in documents {
            let Some(original) = self.snapshots.get(id) else {
                return Err(Reject::UnknownDocument);
            };
            if &document.id != id || document.snapshot() != *original || !document.safe_for_input()
            {
                return Err(Reject::Changed);
            }
        }
        Ok(())
    }

    fn recheck_scope(&mut self, documents: &BTreeMap<DocumentId, Document>) -> Result<(), Reject> {
        self.validate_scope(documents)
            .inspect_err(|_| self.takeover())
    }

    pub fn playback_allowed(
        &mut self,
        ticket: DialogueTicket,
        documents: &BTreeMap<DocumentId, Document>,
    ) -> bool {
        self.playback
            && ticket.kind != InputKind::Listening
            && self.current(ticket).is_ok()
            && self.recheck_scope(documents).is_ok()
    }

    pub fn typed(&mut self, documents: &BTreeMap<DocumentId, Document>) -> DialogueTicket {
        self.submit(InputKind::Typed, documents)
    }

    pub fn listen(
        &mut self,
        source: AudioSource,
        documents: &BTreeMap<DocumentId, Document>,
    ) -> Result<DialogueTicket, Reject> {
        if self.stopped {
            return Err(Reject::Stopped);
        }
        if !self.microphone {
            return Err(Reject::MicrophoneOff);
        }
        if matches!(source, AudioSource::Playback) {
            return Err(Reject::SelfPlayback);
        }
        Ok(self.submit(InputKind::Listening, documents))
    }

    pub fn settle(
        &mut self,
        ticket: DialogueTicket,
        transcript: &str,
    ) -> Result<DialogueTicket, Reject> {
        self.current(ticket)?;
        if ticket.kind != InputKind::Listening {
            return Err(Reject::AlreadySettled);
        }

        if !safe_insertion(transcript, Field::SingleLine) {
            self.takeover();
            return Err(Reject::UnsafeTranscript);
        }

        let settled = DialogueTicket {
            kind: InputKind::Speech,
            ..ticket
        };
        self.latest = Some(settled);
        Ok(settled)
    }

    fn submit(
        &mut self,
        kind: InputKind,
        documents: &BTreeMap<DocumentId, Document>,
    ) -> DialogueTicket {
        self.next_id = self.next_id.wrapping_add(1);
        let ticket = DialogueTicket {
            controller: self.controller,
            id: self.next_id,
            gate: self.gate,
            kind,
        };
        self.latest = Some(ticket);
        self.applied = false;
        self.snapshots.clear();
        for (document_id, document) in documents {
            self.snapshots.insert(*document_id, document.snapshot());
        }
        ticket
    }

    pub fn stop(&mut self) {
        self.takeover();
        self.stopped = true;
        self.gate = self.gate.wrapping_add(1);
    }

    pub fn resume(&mut self) {
        if self.stopped {
            self.takeover();
            self.gate = self.gate.wrapping_add(1);
            self.stopped = false;
        }
    }

    pub fn takeover(&mut self) {
        self.latest = None;
        self.applied = false;
        self.snapshots.clear();
    }

    fn current(&self, ticket: DialogueTicket) -> Result<(), Reject> {
        if ticket.controller != self.controller {
            return Err(Reject::ForeignTicket);
        }
        if self.stopped || ticket.gate != self.gate {
            return Err(Reject::Stopped);
        }
        if self.latest != Some(ticket) {
            return Err(Reject::Late);
        }
        Ok(())
    }

    pub fn apply(
        &mut self,
        ticket: DialogueTicket,
        edits: &[DialogueEdit],
        documents: &mut BTreeMap<DocumentId, Document>,
    ) -> Result<Vec<EditReceipt>, Reject> {
        self.current(ticket)?;
        if ticket.kind == InputKind::Listening {
            return Err(Reject::Unsettled);
        }
        if self.applied {
            return Err(Reject::AlreadyApplied);
        }

        if edits.is_empty() {
            return Err(Reject::UnsafeTranscript);
        }
        self.recheck_scope(documents)?;
        let mut seen = std::collections::BTreeSet::new();
        for edit in edits {
            if edit.ticket != ticket {
                return Err(Reject::Late);
            }
            let doc = documents
                .get(&edit.document)
                .ok_or(Reject::UnknownDocument)?;
            let field = doc.permission.ok_or(Reject::Changed)?;
            if !safe_insertion(&edit.replacement, field) {
                return Err(Reject::UnsafeTranscript);
            }
            if !seen.insert(edit.document)
                || doc.target != edit.target
                || doc.safety_epoch != edit.epoch
            {
                return Err(Reject::Changed);
            }
        }

        let mut receipts = Vec::with_capacity(edits.len());
        for edit in edits {
            let document = documents
                .get_mut(&edit.document)
                .expect("validated destination");
            receipts.push(document.replace_selection(
                &edit.replacement,
                ticket.controller,
                ticket.id,
            ));
            self.snapshots.insert(edit.document, document.snapshot());
        }
        self.applied = true;
        Ok(receipts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection_round_trip(document: &mut Document) {
        let original = document.selection();
        document.set_selection(Selection { start: 0, end: 0 });
        document.set_selection(original);
    }

    fn focus_round_trip(document: &mut Document) {
        document.set_focused(false);
        document.set_focused(true);
    }

    fn target_round_trip(document: &mut Document) {
        let original = document.target();
        document.set_target(target(2, 8));
        document.set_target(original);
        document.set_permission(Some(Field::SingleLine));
    }

    fn permission_round_trip(document: &mut Document) {
        document.set_permission(None);
        document.set_permission(Some(Field::SingleLine));
    }

    fn composition_round_trip(document: &mut Document) {
        document.set_composing(true);
        document.set_composing(false);
    }

    fn spoken(
        controller: &mut DialogueController,
        docs: &BTreeMap<DocumentId, Document>,
    ) -> DialogueTicket {
        controller.allow_microphone(true);
        let ticket = controller.listen(AudioSource::Owner, docs).unwrap();
        controller.settle(ticket, "改期").unwrap()
    }

    fn approved(id: DocumentId, target: TargetId, text: &str) -> Document {
        let mut document = Document::new(id, target, text);
        document.set_permission(Some(Field::SingleLine));
        document
    }

    fn target(window: u64, control: u64) -> TargetId {
        TargetId { window, control }
    }

    #[test]
    fn rejects_unknown_targets() {
        let id = DocumentId(1);
        for (window, control) in [(0, 1), (1, 0)] {
            let document = approved(id, target(window, control), "before");
            let mut controller = DialogueController::default();
            let mut docs = BTreeMap::from([(id, document.clone())]);
            let ticket = controller.typed(&docs);
            let edit = ticket.edit(&document, "draft").unwrap();
            let expected_docs = docs.clone();
            assert_eq!(
                LiteralDictation::default().begin(&document),
                Err(Reject::Changed)
            );
            assert_eq!(
                controller.apply(ticket, &[edit], &mut docs),
                Err(Reject::Changed)
            );
            assert_eq!(docs, expected_docs);
        }
    }

    #[test]
    fn verified_release_gates_literal_dictation() {
        let mut doc = approved(DocumentId(1), target(1, 7), "draft");
        let mut d = LiteralDictation::default();
        let t = d.begin(&doc).unwrap();
        assert_eq!(d.complete(t, &mut doc, "early"), Err(Reject::NotReleased));
        d.stop();
        assert_eq!(d.release(t), Err(Reject::Stopped));
        assert_eq!(d.complete(t, &mut doc, "late"), Err(Reject::Stopped));

        let old = d.begin(&doc).unwrap();
        let newer = d.begin(&doc).unwrap();
        assert_eq!(d.release(old), Err(Reject::Late));
        assert_eq!(
            d.complete(newer, &mut doc, "early"),
            Err(Reject::NotReleased)
        );
        assert_eq!(doc.text(), "draft");
        assert_eq!(doc.revision(), 0);
        d.release(newer).unwrap();
        assert_eq!(d.release(newer), Err(Reject::AlreadyReleased));
        d.complete(newer, &mut doc, "undo").unwrap();
        assert_eq!(
            d.complete(newer, &mut doc, "redo"),
            Err(Reject::AlreadyApplied)
        );
        assert_eq!(doc.text(), "draftundo");
        assert_eq!(doc.revision(), 1);
    }

    #[test]
    fn rejects_late_edit_after_document_changes() {
        for replacement in [None, Some("other")] {
            let mut controller = DialogueController::default();
            let id = DocumentId(1);
            let mut docs = BTreeMap::from([(id, approved(id, target(1, 7), "first"))]);
            let t = spoken(&mut controller, &docs);

            match replacement {
                Some(text) => {
                    docs.insert(id, approved(id, target(1, 7), text));
                }
                None => docs.get_mut(&id).unwrap().user_edit("manual"),
            }

            let expected = docs.clone();
            let edit = t.edit(&docs[&id], "wrong").unwrap();

            assert_eq!(
                controller.apply(t, &[edit], &mut docs),
                Err(Reject::Changed)
            );
            assert_eq!(docs, expected);
        }
    }

    #[test]
    fn voice_playback_and_stop_gate() {
        let id = DocumentId(1);
        let mut docs = BTreeMap::from([(id, approved(id, target(1, 7), "draft"))]);
        let mut c = DialogueController::default();

        assert_eq!(
            c.listen(AudioSource::Owner, &docs),
            Err(Reject::MicrophoneOff)
        );
        c.allow_microphone(true);
        let t = c.listen(AudioSource::Owner, &docs).unwrap();
        assert!(!c.playback_allowed(t, &docs));

        assert_eq!(t.edit(&docs[&id], "work"), Err(Reject::Unsettled));
        assert_eq!(c.apply(t, &[], &mut docs), Err(Reject::Unsettled));
        assert_eq!(docs[&id].text(), "draft");
        assert_eq!(docs[&id].revision(), 0);

        assert_eq!(c.settle(t, " \t\r\n "), Err(Reject::UnsafeTranscript));

        let t2 = c.listen(AudioSource::Owner, &docs).unwrap();
        assert_eq!(c.settle(t, "迟到的语音"), Err(Reject::Late));
        assert_eq!(c.apply(t, &[], &mut docs), Err(Reject::Late));

        let t2 = c.settle(t2, "corrected speech 修正").unwrap();
        assert!(!c.playback_allowed(t2, &docs));
        c.allow_playback(true);
        assert!(c.playback_allowed(t2, &docs));
        assert_eq!(
            c.listen(AudioSource::Playback, &docs),
            Err(Reject::SelfPlayback)
        );
        assert!(c.playback_allowed(t2, &docs));

        let t3 = c.listen(AudioSource::Owner, &docs).unwrap();
        assert!(!c.playback_allowed(t2, &docs));
        assert_eq!(c.settle(t2, "再次修正"), Err(Reject::Late));
        let late = t2.edit(&docs[&id], "work").unwrap();
        assert_eq!(c.apply(t2, &[late], &mut docs), Err(Reject::Late));
        assert_eq!(docs[&id].text(), "draft");
        assert_eq!(docs[&id].revision(), 0);

        c.stop();
        assert!(!c.playback_allowed(t3, &docs));
        assert_eq!(c.settle(t3, "停止后语音"), Err(Reject::Stopped));
        assert_eq!(c.apply(t3, &[], &mut docs), Err(Reject::Stopped));
        assert_eq!(docs[&id].text(), "draft");
        assert_eq!(docs[&id].revision(), 0);
    }

    #[test]
    fn typed_revoke_mic_and_latest_apply() {
        let id = DocumentId(1);
        let mut docs = BTreeMap::from([(id, approved(id, target(1, 7), "draft"))]);
        let mut c = DialogueController::default();

        c.allow_microphone(true);
        let pending = c.listen(AudioSource::Owner, &docs).unwrap();
        c.allow_microphone(false);
        assert!(!c.playback_allowed(pending, &docs));
        assert_eq!(c.settle(pending, "待定语音"), Err(Reject::Late));
        assert_eq!(docs[&id].text(), "draft");
        assert_eq!(docs[&id].revision(), 0);

        c.allow_microphone(true);
        let stalled = c.listen(AudioSource::Owner, &docs).unwrap();
        let typed1 = c.typed(&docs);
        assert_eq!(c.settle(stalled, "迟到语音"), Err(Reject::Late));
        let typed2 = c.typed(&docs);
        c.allow_microphone(false);

        let stale = typed1.edit(&docs[&id], "old").unwrap();
        assert_eq!(c.apply(typed1, &[stale], &mut docs), Err(Reject::Late));
        let edit = typed2.edit(&docs[&id], "work").unwrap();
        c.apply(typed2, &[edit], &mut docs).unwrap();
        assert_eq!(docs[&id].text(), "draftwork");
        assert_eq!(docs[&id].revision(), 1);

        let again = typed2.edit(&docs[&id], "again").unwrap();
        assert_eq!(
            c.apply(typed2, &[again], &mut docs),
            Err(Reject::AlreadyApplied)
        );
        assert_eq!(docs[&id].text(), "draftwork");
        assert_eq!(docs[&id].revision(), 1);

        c.allow_microphone(true);
        let voice = c.listen(AudioSource::Owner, &docs).unwrap();
        let voice = c.settle(voice, "回放 voice").unwrap();
        c.allow_playback(true);
        assert!(c.playback_allowed(voice, &docs));
        c.stop();
        assert!(!c.playback_allowed(voice, &docs));
        assert_eq!(c.settle(voice, "停止后修正"), Err(Reject::Stopped));
        let never = voice.edit(&docs[&id], "never").unwrap();
        assert_eq!(c.apply(voice, &[never], &mut docs), Err(Reject::Stopped));
        assert_eq!(docs[&id].text(), "draftwork");
        assert_eq!(docs[&id].revision(), 1);
    }

    #[test]
    fn correction_schedule_keeps_stale_rejected_and_latest_once() {
        for valid_time in [0u8, 1u8] {
            let a = DocumentId(1);
            let b = DocumentId(2);
            let mut docs = BTreeMap::from([
                (a, approved(a, target(10, 1), "notice: ")),
                (b, approved(b, target(20, 3), "draft: ")),
            ]);
            let mut c = DialogueController::default();
            c.allow_microphone(true);
            c.allow_playback(true);

            let old = c.listen(AudioSource::Owner, &docs).unwrap();
            let old = c.settle(old, "Wednesday").unwrap();
            assert!(c.playback_allowed(old, &docs));

            let stale = [
                old.edit(&docs[&a], "Wed 14:00").unwrap(),
                old.edit(&docs[&b], "Wed 14:00").unwrap(),
            ];
            let correction = c.listen(AudioSource::Owner, &docs).unwrap();
            assert!(!c.playback_allowed(old, &docs));
            assert_eq!(c.settle(old, "Wednesday"), Err(Reject::Late));
            assert_eq!(docs[&a].text(), "notice: ");
            assert_eq!(docs[&b].text(), "draft: ");
            let correction = c.settle(correction, "不，改到周五下午三点半").unwrap();
            assert!(!c.playback_allowed(old, &docs));

            let valid = [
                correction.edit(&docs[&a], "Fri 15:30").unwrap(),
                correction.edit(&docs[&b], "Fri 15:30").unwrap(),
            ];

            let mut latest = None;
            for tick in 0..=1 {
                if tick == valid_time {
                    latest = Some(c.apply(correction, &valid, &mut docs).unwrap());
                } else {
                    assert!(matches!(c.apply(old, &stale, &mut docs), Err(Reject::Late)));
                }
            }

            let r = latest.unwrap();
            assert_eq!(r.len(), 2);
            assert_eq!(r[0].document, a);
            assert_eq!(r[1].document, b);
            assert_eq!(r[0].target, target(10, 1));
            assert_eq!(r[1].target, target(20, 3));
            assert_eq!(docs[&a].text(), "notice: Fri 15:30");
            assert_eq!(docs[&b].text(), "draft: Fri 15:30");
            assert_eq!(docs[&a].revision(), 1);
            assert_eq!(docs[&b].revision(), 1);
            assert!(!c.playback_allowed(old, &docs));
        }
    }

    #[test]
    fn a_correction_cannot_relabel_an_old_proposal() {
        let id = DocumentId(1);
        let mut docs = BTreeMap::from([(id, approved(id, target(1, 1), "draft"))]);
        let mut c = DialogueController::default();
        let old = c.typed(&docs);
        let stale = old.edit(&docs[&id], "old").unwrap();
        let correction = c.typed(&docs);
        assert_ne!(old, correction);
        assert_eq!(c.apply(correction, &[stale], &mut docs), Err(Reject::Late));
        assert_eq!(docs[&id].text(), "draft");
    }

    #[test]
    fn a_changed_source_blocks_the_outgoing_draft_and_playback() {
        let a = DocumentId(1);
        let b = DocumentId(2);
        let mut docs = BTreeMap::from([
            (a, approved(a, target(1, 5), "notice")),
            (b, approved(b, target(2, 1), "")),
        ]);
        let mut c = DialogueController::default();
        c.allow_playback(true);
        let t = c.typed(&docs);
        let copy = t.edit(&docs[&b], docs[&a].text()).unwrap();
        assert!(c.playback_allowed(t, &docs));
        docs.get_mut(&a).unwrap().set_composing(true);
        assert_eq!(c.apply(t, &[copy], &mut docs), Err(Reject::Changed));
        assert!(!c.playback_allowed(t, &docs));
        assert!(docs[&b].text().is_empty());
    }

    #[test]
    fn playback_requires_settled_speech_and_continuing_permission() {
        let id = DocumentId(1);
        let docs = BTreeMap::from([(id, approved(id, target(1, 1), "draft"))]);
        let mut c = DialogueController::default();
        c.allow_microphone(true);
        c.allow_playback(true);
        let t = c.listen(AudioSource::Owner, &docs).unwrap();
        assert!(!c.playback_allowed(t, &docs));
        let t = c.settle(t, "明天").unwrap();
        assert!(c.playback_allowed(t, &docs));
        c.allow_microphone(false);
        assert!(!c.playback_allowed(t, &docs));
    }

    #[test]
    fn dialogue_can_insert_a_two_line_body_without_enter() {
        let id = DocumentId(1);
        let mut docs = BTreeMap::from([(id, approved(id, target(1, 2), ""))]);
        let mut c = DialogueController::default();
        docs.get_mut(&id)
            .unwrap()
            .set_permission(Some(Field::Multiline));
        let t = c.typed(&docs);
        let body = "Meeting notice\nFriday afternoon";
        let edit = t.edit(&docs[&id], body).unwrap();
        c.apply(t, &[edit], &mut docs).unwrap();
        assert_eq!(docs[&id].text(), body);
        assert_eq!(docs[&id].revision(), 1);
    }

    #[test]
    fn unverified_fields_deny_both_paths() {
        let id = DocumentId(1);
        let mut replaced = approved(id, target(1, 5), "");
        replaced.set_target(target(1, 6));
        assert_eq!(
            LiteralDictation::default().begin(&replaced),
            Err(Reject::Changed)
        );
        let doc = Document::new(id, target(1, 1), "");
        assert_eq!(
            LiteralDictation::default().begin(&doc),
            Err(Reject::Changed)
        );
        let mut docs = BTreeMap::from([(id, doc)]);
        let mut c = DialogueController::default();
        let ticket = c.typed(&docs);
        let edit = ticket.edit(&docs[&id], "work").unwrap();
        assert_eq!(c.apply(ticket, &[edit], &mut docs), Err(Reject::Changed));
        assert!(docs[&id].text().is_empty());
    }

    #[test]
    fn a_proposal_from_partial_speech_cannot_survive_settlement() {
        let id = DocumentId(1);
        let mut docs = BTreeMap::from([(id, approved(id, target(1, 1), ""))]);
        let mut c = DialogueController::default();
        c.allow_microphone(true);
        let ticket = c.listen(AudioSource::Owner, &docs).unwrap();
        assert_eq!(ticket.edit(&docs[&id], "partial"), Err(Reject::Unsettled));
        let ticket = c.settle(ticket, "corrected").unwrap();
        let edit = ticket.edit(&docs[&id], "corrected").unwrap();
        c.apply(ticket, &[edit], &mut docs).unwrap();
        assert_eq!(docs[&id].text(), "corrected");
    }

    #[test]
    fn restoring_a_missing_source_does_not_revive_work() {
        for during_playback in [false, true] {
            let a = DocumentId(1);
            let b = DocumentId(2);
            let mut docs = BTreeMap::from([
                (a, approved(a, target(1, 5), "source")),
                (b, approved(b, target(2, 1), "")),
            ]);
            let mut c = DialogueController::default();
            c.allow_playback(true);
            let ticket = c.typed(&docs);
            let edits = [ticket.edit(&docs[&b], docs[&a].text()).unwrap()];
            let source = docs.remove(&a).unwrap();
            if during_playback {
                assert!(!c.playback_allowed(ticket, &docs));
            } else {
                assert_eq!(
                    c.apply(ticket, &edits, &mut docs),
                    Err(Reject::UnknownDocument)
                );
            }
            docs.insert(a, source);
            assert!(!c.playback_allowed(ticket, &docs));
            assert_eq!(c.apply(ticket, &edits, &mut docs), Err(Reject::Late));
            assert!(docs[&b].text().is_empty());
        }
    }

    #[test]
    fn dictation_inserts_literal_text_once_at_original_caret() {
        let mut document = approved(DocumentId(1), target(1, 7), "前后");
        document.set_selection(Selection { start: 1, end: 1 });
        let mut dictation = LiteralDictation::default();
        let ticket = dictation.begin(&document).unwrap();
        dictation.release(ticket).unwrap();
        let receipt = dictation
            .complete(ticket, &mut document, "把这段话发给小李")
            .unwrap();
        assert_eq!(document.text(), "前把这段话发给小李后");
        assert_eq!(document.selection(), Selection { start: 9, end: 9 });
        assert_eq!(document.revision(), 1);
        assert_eq!(receipt.ticket, 1);
        assert_eq!(receipt.document, DocumentId(1));
        assert_eq!(receipt.target, target(1, 7));
        assert_eq!(receipt.before_revision, 0);
        assert_eq!(receipt.after_revision, 1);

        assert_eq!(
            dictation.complete(ticket, &mut document, "重复"),
            Err(Reject::AlreadyApplied)
        );
        assert_eq!(document.text(), "前把这段话发给小李后");
        assert_eq!(document.revision(), 1);
    }

    #[test]
    fn dictation_rejects_unsafe_transcripts_without_consuming_the_ticket() {
        let mut document = approved(DocumentId(1), target(1, 7), "abc");
        let mut dictation = LiteralDictation::default();
        let ticket = dictation.begin(&document).unwrap();
        dictation.release(ticket).unwrap();
        let too_long = "x".repeat(4097);
        for bad in ["", "\r", "a\u{1b}b", too_long.as_str()] {
            assert_eq!(
                dictation.complete(ticket, &mut document, bad),
                Err(Reject::UnsafeTranscript)
            );
        }
        assert_eq!(document.text(), "abc");
        assert_eq!(document.revision(), 0);

        let receipt = dictation
            .complete(ticket, &mut document, "安全文本")
            .unwrap();
        assert_eq!(document.text(), "abc安全文本");
        assert_eq!(receipt.after_revision, 1);
    }

    #[test]
    fn dictation_rejects_changed_admission_factors_and_cannot_revalidate() {
        fn unfocus(document: &mut Document) {
            document.set_focused(false);
        }
        fn move_caret(document: &mut Document) {
            document.set_selection(Selection { start: 0, end: 0 });
        }
        fn break_selection(document: &mut Document) {
            document.set_selection(Selection { start: 0, end: 99 });
        }
        fn compose(document: &mut Document) {
            document.set_composing(true);
        }
        fn revoke_permission(document: &mut Document) {
            document.set_permission(None);
        }
        fn replace_target(document: &mut Document) {
            document.set_target(target(2, 8));
        }
        fn swap_document(document: &mut Document) {
            let target = document.target();
            *document = approved(DocumentId(2), target, "前后");
        }
        for mutate in [
            unfocus as fn(&mut Document),
            focus_round_trip,
            move_caret,
            break_selection,
            selection_round_trip,
            compose,
            composition_round_trip,
            revoke_permission,
            permission_round_trip,
            replace_target,
            target_round_trip,
            swap_document,
        ] {
            let mut changed = approved(DocumentId(1), target(1, 7), "前后");
            let mut dictation = LiteralDictation::default();
            let ticket = dictation.begin(&changed).unwrap();
            dictation.release(ticket).unwrap();
            mutate(&mut changed);
            assert_eq!(
                dictation.complete(ticket, &mut changed, "旧"),
                Err(Reject::Changed)
            );
            assert_eq!(changed.text(), "前后");
            assert_eq!(changed.revision(), 0);
        }
    }

    #[test]
    fn dictation_refuses_unsafe_or_non_caret_admission() {
        let mut unfocused = approved(DocumentId(1), target(1, 7), "前后");
        unfocused.set_focused(false);
        let mut composing = approved(DocumentId(1), target(1, 7), "前后");
        composing.set_composing(true);
        let mut unpermitted = approved(DocumentId(1), target(1, 7), "前后");
        unpermitted.set_permission(None);
        let mut invalid = approved(DocumentId(1), target(1, 7), "前后");
        invalid.set_selection(Selection { start: 0, end: 99 });
        let mut range = approved(DocumentId(1), target(1, 7), "前后");
        range.set_selection(Selection { start: 0, end: 1 });
        for document in [unfocused, composing, unpermitted, invalid, range] {
            let mut dictation = LiteralDictation::default();
            assert_eq!(dictation.begin(&document), Err(Reject::Changed));
        }
    }

    #[test]
    fn literal_dictation_only_newest_job_may_insert() {
        for newest_first in [false, true] {
            let mut doc = approved(DocumentId(1), target(1, 7), "草稿");
            let mut dictation = LiteralDictation::default();
            let older = dictation.begin(&doc).unwrap();
            dictation.release(older).unwrap();
            let newer = dictation.begin(&doc).unwrap();
            dictation.release(newer).unwrap();

            if newest_first {
                dictation.complete(newer, &mut doc, "新").unwrap();
            }
            assert_eq!(dictation.complete(older, &mut doc, "旧"), Err(Reject::Late));
            if !newest_first {
                assert_eq!(doc.text(), "草稿");
                dictation.complete(newer, &mut doc, "新").unwrap();
            }
            assert_eq!(
                dictation.complete(newer, &mut doc, "重复"),
                Err(Reject::AlreadyApplied)
            );
            assert_eq!(doc.text(), "草稿新");
            assert_eq!(doc.revision(), 1);
        }
    }

    #[test]
    fn dictation_invalidates_old_results_and_stop_fences_only_earlier_tickets() {
        let mut document = approved(DocumentId(1), target(1, 7), "初稿");
        let mut dictation = LiteralDictation::default();
        let old = dictation.begin(&document).unwrap();
        dictation.release(old).unwrap();
        document.user_edit("人工接管");
        assert_eq!(
            dictation.complete(old, &mut document, "旧转写"),
            Err(Reject::Changed)
        );
        assert_eq!(document.text(), "人工接管");
        assert_eq!(document.revision(), 1);

        let fenced = dictation.begin(&document).unwrap();
        dictation.release(fenced).unwrap();
        dictation.stop();
        assert_eq!(
            dictation.complete(fenced, &mut document, "迟到"),
            Err(Reject::Stopped)
        );
        assert_eq!(document.text(), "人工接管");

        let fresh = dictation.begin(&document).unwrap();
        dictation.release(fresh).unwrap();
        let receipt = dictation.complete(fresh, &mut document, "新转写").unwrap();
        assert_eq!(document.text(), "人工接管新转写");
        assert_eq!(receipt.before_revision, 1);
        assert_eq!(receipt.after_revision, 2);
    }

    #[test]
    fn dialogue_applies_latest_correction_and_rejects_old_or_duplicate_results() {
        let mut controller = DialogueController::default();
        let document = approved(DocumentId(1), target(1, 7), "原稿");
        let mut documents = BTreeMap::from([(document.id(), document.clone())]);
        let old = spoken(&mut controller, &documents);
        let current = controller.typed(&documents);

        let old_edit = old.edit(&document, "旧").unwrap();
        assert_eq!(
            controller.apply(old, &[old_edit], &mut documents),
            Err(Reject::Late)
        );
        assert_eq!(documents[&DocumentId(1)].text(), "原稿");

        let current_edit = current.edit(&document, "新").unwrap();
        let receipts = controller
            .apply(current, &[current_edit], &mut documents)
            .unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].ticket, 2);
        assert_eq!(receipts[0].document, DocumentId(1));
        assert_eq!(receipts[0].before_revision, 0);
        assert_eq!(receipts[0].after_revision, 1);
        assert_eq!(documents[&DocumentId(1)].text(), "原稿新");

        let duplicate = current.edit(&documents[&DocumentId(1)], "重复").unwrap();
        assert_eq!(
            controller.apply(current, &[duplicate], &mut documents),
            Err(Reject::AlreadyApplied)
        );
        assert_eq!(documents[&DocumentId(1)].text(), "原稿新");
        assert_eq!(
            controller.apply(old, &[], &mut documents),
            Err(Reject::Late)
        );

        let latest = spoken(&mut controller, &documents);
        let latest_edit = latest.edit(&documents[&DocumentId(1)], "再改").unwrap();
        let receipts = controller
            .apply(latest, &[latest_edit], &mut documents)
            .unwrap();
        assert_eq!(documents[&DocumentId(1)].text(), "原稿新再改");
        assert_eq!(receipts[0].before_revision, 1);
        assert_eq!(receipts[0].after_revision, 2);
    }

    #[test]
    fn dialogue_rejects_changed_document_factors_even_after_restore() {
        fn invalid_selection_round_trip(document: &mut Document) {
            let original = document.selection();
            document.set_selection(Selection { start: 0, end: 99 });
            document.set_selection(original);
        }
        for mutate in [
            selection_round_trip as fn(&mut Document),
            invalid_selection_round_trip,
            focus_round_trip,
            composition_round_trip,
            permission_round_trip,
            target_round_trip,
        ] {
            let document = approved(DocumentId(1), target(1, 7), "原稿");
            let mut documents = BTreeMap::from([(document.id(), document.clone())]);
            let mut controller = DialogueController::default();
            let ticket = spoken(&mut controller, &documents);
            let edit = ticket.edit(&document, "旧").unwrap();
            mutate(documents.get_mut(&DocumentId(1)).unwrap());
            assert_eq!(
                controller.apply(ticket, &[edit], &mut documents),
                Err(Reject::Changed)
            );
            assert_eq!(documents[&DocumentId(1)].text(), "原稿");
            assert_eq!(documents[&DocumentId(1)].revision(), 0);
        }

        let document = approved(DocumentId(1), target(1, 7), "原稿");
        let mut documents = BTreeMap::from([(document.id(), document.clone())]);
        let mut controller = DialogueController::default();
        let ticket = spoken(&mut controller, &documents);
        let edit = ticket.edit(&document, "旧").unwrap();
        documents
            .get_mut(&DocumentId(1))
            .unwrap()
            .user_edit("人工接管");
        assert_eq!(
            controller.apply(ticket, &[edit], &mut documents),
            Err(Reject::Changed)
        );
        assert_eq!(documents[&DocumentId(1)].text(), "人工接管");
        assert_eq!(documents[&DocumentId(1)].revision(), 1);
    }

    #[test]
    fn takeover_invalidates_pending_result_without_latching_stop() {
        let mut controller = DialogueController::default();
        let document = approved(DocumentId(1), target(1, 7), "原稿");
        let mut documents = BTreeMap::from([(document.id(), document.clone())]);
        let ticket = spoken(&mut controller, &documents);
        let stale = ticket.edit(&document, "覆盖").unwrap();
        documents
            .get_mut(&document.id())
            .unwrap()
            .user_edit("人工接管");
        controller.takeover();
        assert_eq!(
            controller.apply(ticket, &[stale], &mut documents),
            Err(Reject::Late)
        );
        assert_eq!(documents[&DocumentId(1)].text(), "人工接管");

        let fresh = controller.typed(&documents);
        let edit = fresh.edit(&documents[&DocumentId(1)], "后续").unwrap();
        let receipts = controller.apply(fresh, &[edit], &mut documents).unwrap();
        assert_eq!(documents[&DocumentId(1)].text(), "人工接管后续");
        assert_eq!(receipts[0].before_revision, 1);
        assert_eq!(receipts[0].after_revision, 2);
    }

    #[test]
    fn stop_fences_pending_and_stopped_submissions_until_resume() {
        let mut controller = DialogueController::default();
        let document = approved(DocumentId(1), target(1, 7), "原稿");
        let mut documents = BTreeMap::from([(document.id(), document.clone())]);
        let pending = spoken(&mut controller, &documents);
        controller.stop();
        let while_stopped = controller.typed(&documents);
        let pending_edit = pending.edit(&document, "迟到").unwrap();
        let stopped_edit = while_stopped.edit(&document, "停止中").unwrap();
        assert_eq!(
            controller.apply(pending, &[pending_edit], &mut documents),
            Err(Reject::Stopped)
        );
        assert_eq!(
            controller.apply(while_stopped, &[stopped_edit], &mut documents),
            Err(Reject::Stopped)
        );
        assert_eq!(documents[&DocumentId(1)].text(), "原稿");

        controller.takeover();
        let takeover_edit = while_stopped.edit(&document, "接管不解除停止").unwrap();
        assert_eq!(
            controller.apply(while_stopped, &[takeover_edit], &mut documents),
            Err(Reject::Stopped)
        );
        assert_eq!(documents[&DocumentId(1)].text(), "原稿");

        controller.resume();
        assert_eq!(
            controller.apply(while_stopped, &[], &mut documents),
            Err(Reject::Stopped)
        );
        let fresh = controller.typed(&documents);
        let fresh_edit = fresh.edit(&documents[&DocumentId(1)], "恢复").unwrap();
        let receipts = controller
            .apply(fresh, &[fresh_edit], &mut documents)
            .unwrap();
        assert_eq!(documents[&DocumentId(1)].text(), "原稿恢复");
        assert_eq!(receipts[0].ticket, fresh.id);
    }

    #[test]
    fn dialogue_batch_is_atomic_and_emits_independent_receipts() {
        let mut controller = DialogueController::default();
        let first = approved(DocumentId(1), target(1, 1), "a");
        let second = approved(DocumentId(2), target(1, 2), "b");
        let mut documents =
            BTreeMap::from([(first.id(), first.clone()), (second.id(), second.clone())]);

        let ticket = controller.typed(&documents);
        let bad_edits = [
            ticket.edit(&first, "1").unwrap(),
            DialogueEdit {
                target: target(9, 9),
                ..ticket.edit(&second, "2").unwrap()
            },
        ];
        assert_eq!(
            controller.apply(ticket, &bad_edits, &mut documents),
            Err(Reject::Changed)
        );
        assert_eq!(documents[&first.id()].text(), "a");
        assert_eq!(documents[&second.id()].text(), "b");

        let valid_edits = [
            ticket.edit(&first, "1").unwrap(),
            ticket.edit(&second, "2").unwrap(),
        ];
        let receipts = controller
            .apply(ticket, &valid_edits, &mut documents)
            .unwrap();
        assert_eq!(receipts.len(), 2);
        assert_ne!(receipts[0], receipts[1]);
        assert_eq!(receipts[0].controller, receipts[1].controller);
        assert_eq!(receipts[0].ticket, ticket.id);
        assert_eq!(receipts[1].ticket, ticket.id);
        assert_eq!(receipts[0].document, first.id());
        assert_eq!(receipts[1].document, second.id());
        assert_eq!(receipts[0].target, first.target());
        assert_eq!(receipts[1].target, second.target());
        assert_eq!(receipts[0].before_revision, 0);
        assert_eq!(receipts[0].after_revision, 1);
        assert_eq!(receipts[1].before_revision, 0);
        assert_eq!(receipts[1].after_revision, 1);
        assert_eq!(documents[&first.id()].text(), "a1");
        assert_eq!(documents[&second.id()].text(), "b2");
        assert_eq!(
            controller.apply(ticket, &valid_edits, &mut documents),
            Err(Reject::AlreadyApplied)
        );

        let ticket = spoken(&mut controller, &documents);
        let before_first = documents[&first.id()].clone();
        let before_second = documents[&second.id()].clone();
        let missing = DialogueEdit {
            document: DocumentId(9),
            ..ticket.edit(&first, "x").unwrap()
        };
        let valid_second = ticket.edit(&documents[&second.id()], "y").unwrap();
        assert_eq!(
            controller.apply(ticket, &[valid_second.clone(), missing], &mut documents),
            Err(Reject::UnknownDocument)
        );
        assert_eq!(documents[&first.id()], before_first);
        assert_eq!(documents[&second.id()], before_second);

        let unsafe_edit = DialogueEdit {
            replacement: "换\n行".into(),
            ..ticket.edit(&documents[&second.id()], "ignored").unwrap()
        };
        assert_eq!(
            controller.apply(ticket, &[valid_second, unsafe_edit], &mut documents),
            Err(Reject::UnsafeTranscript)
        );
        assert_eq!(documents[&second.id()], before_second);

        let ticket = spoken(&mut controller, &documents);
        let edits = [
            ticket.edit(&documents[&first.id()], "A").unwrap(),
            ticket.edit(&documents[&second.id()], "B").unwrap(),
        ];
        let receipts = controller.apply(ticket, &edits, &mut documents).unwrap();
        assert_eq!(documents[&first.id()].text(), "a1A");
        assert_eq!(documents[&second.id()].text(), "b2B");
        assert_eq!(receipts[0].before_revision, 1);
        assert_eq!(receipts[1].before_revision, 1);
    }

    #[test]
    fn stop_and_tickets_are_isolated_between_controllers_and_modalities() {
        let document = approved(DocumentId(1), target(1, 7), "原稿");
        let mut documents = BTreeMap::from([(document.id(), document.clone())]);
        let mut dictation = LiteralDictation::default();
        let mut other_dictation = LiteralDictation::default();

        let dictation_ticket = dictation.begin(&document).unwrap();
        dictation.release(dictation_ticket).unwrap();
        let other_ticket = other_dictation.begin(&document).unwrap();
        other_dictation.release(other_ticket).unwrap();
        let mut scratch = document.clone();
        assert_eq!(
            dictation.complete(other_ticket, &mut scratch, "冒名"),
            Err(Reject::ForeignTicket)
        );
        assert_eq!(scratch.text(), "原稿");
        let receipt = dictation
            .complete(dictation_ticket, &mut scratch, "甲")
            .unwrap();
        assert_eq!(scratch.text(), "原稿甲");
        assert_eq!(receipt.document, document.id());

        let mut dialogue_a = DialogueController::default();
        let mut dialogue_b = DialogueController::default();
        let ticket_b = dialogue_b.typed(&documents);
        let edit_b = ticket_b.edit(&document, "乙").unwrap();
        dialogue_a.stop();
        let receipts = dialogue_b
            .apply(ticket_b, &[edit_b], &mut documents)
            .unwrap();
        assert_eq!(documents[&document.id()].text(), "原稿乙");
        assert_eq!(receipts.len(), 1);

        let mut dictation_doc = approved(DocumentId(2), target(2, 1), "独立");
        let mut independent_dictation = LiteralDictation::default();
        let independent_ticket = independent_dictation.begin(&dictation_doc).unwrap();
        independent_dictation.release(independent_ticket).unwrap();
        independent_dictation
            .complete(independent_ticket, &mut dictation_doc, "旁路")
            .unwrap();
        assert_eq!(dictation_doc.text(), "独立旁路");

        let ticket_a = dialogue_a.typed(&documents);
        let edit_a = ticket_a.edit(&documents[&document.id()], "甲").unwrap();
        assert_eq!(
            dialogue_a.apply(ticket_a, &[edit_a], &mut documents),
            Err(Reject::Stopped)
        );

        let ticket_b_again = spoken(&mut dialogue_b, &documents);
        let foreign_edit = ticket_b_again
            .edit(&documents[&document.id()], "越权")
            .unwrap();
        assert_eq!(
            dialogue_a.apply(ticket_b_again, &[foreign_edit], &mut documents),
            Err(Reject::ForeignTicket)
        );
        assert_eq!(documents[&document.id()].text(), "原稿乙");

        let receipts = dialogue_b
            .apply(
                ticket_b_again,
                &[ticket_b_again
                    .edit(&documents[&document.id()], "丙")
                    .unwrap()],
                &mut documents,
            )
            .unwrap();
        assert_eq!(documents[&document.id()].text(), "原稿乙丙");
        assert_eq!(receipts[0].ticket, ticket_b_again.id);
    }
}
