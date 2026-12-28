/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;

use embedder_traits::{
    ClipboardAction, EditingAction, EditingDirection, EditingMotion, EmbedderMsg, InputEventResult,
    ModifySelection, MouseButton,
};
use js::context::{JSContext, NoGC};
use keyboard_types::{
    CompositionEvent, CompositionState, Key, KeyState, KeyboardEvent as KeyboardTypesEvent,
    Modifiers, NamedKey, ShortcutMatcher,
};
use layout_api::{QueryMsg, SegmentGranularity};
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::EventBinding::EventMethods;
use script_bindings::codegen::GenericBindings::HTMLElementBinding::HTMLElementMethods;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::SelectionBinding::SelectionMethods;
use script_bindings::codegen::GenericBindings::UIEventBinding::UIEventMethods as _;
use script_bindings::dom::UnrootedDom;
use script_bindings::inheritance::Castable;
use script_bindings::refcounted::Trusted;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use servo_base::generic_channel::GenericCallback;
use servo_base::{Rope, RopeIndex, RopeMovement};

use crate::dom::abstractrange::bp_position;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::clipboardevent::ClipboardEventType;
use crate::dom::event::inputevent::{InputEvent, InputEventFlags};
use crate::dom::event::{EventBubbles, EventCancelable};
use crate::dom::execcommand::execcommands::{DocumentExecCommandSupport, ExecCommandOptions};
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::html::htmlhrelement::HTMLHRElement;
use crate::dom::html::htmlimageelement::HTMLImageElement;
use crate::dom::inputevent::HitTestResult;
use crate::dom::selection_range::{RootedSelectionBoundary, SelectionRange};
use crate::dom::staticrange::StaticRange;
use crate::dom::text::Text;
use crate::dom::text_control::TextControlElement;
use crate::dom::text_input::InputEventType;
use crate::dom::types::{
    ClipboardEvent, DataTransfer, Event, EventTarget, HTMLInputElement, HTMLTextAreaElement,
    MouseEvent, UIEvent,
};
use crate::dom::{Document, Node, NodeTraits};
use crate::drag::document_selection_drag::{
    DocumentDragSegment, DocumentSelectionDragHandler, adjust_anchor_for_user_select,
};
use crate::drag::drag_data_store::{DragDataStore, Kind, Mode};
use crate::drag::drag_gesture::{DragGesture, DragHandler};

#[cfg(target_os = "macos")]
pub(crate) const CMD_OR_CONTROL: Modifiers = Modifiers::META;
#[cfg(not(target_os = "macos"))]
pub(crate) const CMD_OR_CONTROL: Modifiers = Modifiers::CONTROL;

#[cfg(target_os = "macos")]
pub(crate) const ALT_OR_CONTROL: Modifiers = Modifiers::ALT;
#[cfg(not(target_os = "macos"))]
pub(crate) const ALT_OR_CONTROL: Modifiers = Modifiers::CONTROL;

/// A selection action to use when handling mouse button events.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum MouseButtonSelectionAction {
    /// Select a single selection focus node position. This is created via single primary click
    /// or middle clicks.
    MoveCursor,
    /// Select a range at the target point. This is created via double and triple primary clicks.
    SelectRange(SegmentGranularity),
}

impl MouseButtonSelectionAction {
    pub(crate) fn from_mouse_event(mouse_event: &MouseEvent) -> Option<Self> {
        match mouse_event.button() {
            MouseButton::Primary => {}, // continue below
            MouseButton::Auxiliary => return Some(Self::MoveCursor),
            _ => return None,
        }

        // We currently don't do anything for higher click counts, but some platforms do.
        // For example on desktop linux, 4+ click cycle back starting at same as single click:
        // ```
        // const MAX_CLICKS: i32 = 3;
        // let click_count = (click_count - 1) % MAX_CLICKS + 1;
        // ```
        // We should re-examine this when implementing support for platform-specific editing
        // behaviors.
        let click_count = mouse_event.upcast::<UIEvent>().Detail();
        match click_count {
            1 => Some(Self::MoveCursor),
            2 => Some(Self::SelectRange(SegmentGranularity::Word)),
            3 => Some(Self::SelectRange(SegmentGranularity::HardLineBreak)),
            _ => None,
        }
    }
}

impl Document {
    pub(crate) fn editing_context(&self, no_gc: &NoGC, node: &Node) -> EditingContext {
        if let Ok(editing_context) = EditingContext::try_from(node) {
            return editing_context;
        }

        let mut current_node = UnrootedDom::from_ref(node, no_gc);
        while let Some(parent) = current_node.parent_in_flat_tree(no_gc).into_parent() {
            if let Ok(editing_context) = EditingContext::try_from(&**parent) {
                return editing_context;
            }
            current_node = parent;
        }

        EditingContext::Document(DomRoot::from_ref(self))
    }

    /// <https://www.w3.org/TR/clipboard-apis/#clipboard-actions>
    pub(crate) fn handle_clipboard_action(
        &self,
        cx: &mut JSContext,
        editing_context: &EditingContext,
        action: ClipboardAction,
    ) -> InputEventResult {
        let clipboard_event_type = match action {
            ClipboardAction::Copy => ClipboardEventType::Copy,
            ClipboardAction::Cut => ClipboardEventType::Cut,
            ClipboardAction::Paste => ClipboardEventType::Paste,
        };

        // The script_triggered flag is set if the action runs because of a script, e.g. document.execCommand()
        let script_triggered = false;

        // The script_may_access_clipboard flag is set
        // if action is paste and the script thread is allowed to read from clipboard or
        // if action is copy or cut and the script thread is allowed to modify the clipboard
        let script_may_access_clipboard = false;

        // Step 1. If the script-triggered flag is set and the script-may-access-clipboard flag is unset
        if script_triggered && !script_may_access_clipboard {
            return InputEventResult::empty();
        }

        // Step 2. Fire a clipboard event
        let event_target = editing_context.event_target();
        let clipboard_event = self.fire_clipboard_event(cx, &event_target, clipboard_event_type);

        let event = clipboard_event.upcast::<Event>();
        if !event.DefaultPrevented() {
            // Step 3. If the event was not canceled, then
            match clipboard_event.clipboard_event_type() {
                ClipboardEventType::Copy if editing_context.copying_enabled() => {
                    // Step 3.1. Copy the selected contents, if any, to the clipboard.
                    // Implementations should create alternate text/html and text/plain
                    // clipboard formats when content in a web page is selected.
                    if let Some(selection) = editing_context.selection_content(cx) {
                        self.send_to_embedder(EmbedderMsg::SetClipboardText(
                            self.webview_id(),
                            selection,
                        ));
                    }
                    // Step 3.2. Fire a clipboard event named clipboardchange
                    self.fire_clipboard_event(cx, &event_target, ClipboardEventType::Change);

                    // This is how `true` is returned from this function.
                    event.mark_as_handled();
                },
                ClipboardEventType::Cut => {
                    if let Some(selection) = editing_context.selection_content(cx) &&
                        editing_context.cutting_enabled()
                    {
                        let canceled = editing_context.fire_cut_beforeinput_event(cx);
                        if canceled {
                            return InputEventResult::empty();
                        }

                        // Step 3.1. If there is a selection in an editable context where
                        // cutting is enabled, then
                        // Step 3.1.1. Copy the selected contents, if any, to the clipboard.
                        // Implementations should create alternate text/html and text/plain
                        // clipboard formats when content in a web page is selected.
                        self.send_to_embedder(EmbedderMsg::SetClipboardText(
                            self.webview_id(),
                            selection,
                        ));

                        // Step 3.1.2. Remove the contents of the selection from the document
                        // and collapse the selection.
                        editing_context.remove_the_contents_of_the_selection(cx);

                        // Step 3.1.3. Fire a clipboard event named clipboardchange
                        self.fire_clipboard_event(cx, &event_target, ClipboardEventType::Change);

                        // Step 3.1.4. Queue tasks to fire any events that should fire due to
                        // the modification, see §5.3 Integration with other scripts and
                        // events for details.
                        editing_context.fire_cut_events();

                        // This is how `true` is returned from this function.
                        event.mark_as_handled();
                    }
                },
                ClipboardEventType::Paste => {
                    if editing_context.has_selection_or_cursor() &&
                        editing_context.pasting_enabled() &&
                        let Some(text_content) = clipboard_event.text_content()
                    {
                        let canceled =
                            editing_context.fire_paste_beforeinput_event(cx, &text_content);
                        if canceled {
                            return InputEventResult::empty();
                        }

                        // Step 3.1. If there is a selection or cursor in an editable context
                        // where pasting is enabled, then
                        // Step 3.1.1. Insert the most suitable content found on the
                        // clipboard, if any, into the context.
                        editing_context.insert_content(cx, &text_content);

                        // Step 3.1.2. Queue tasks to fire any events that should fire due to
                        // the modification, see §5.3 Integration with other scripts and
                        // events for details.
                        editing_context.fire_paste_events(&text_content);

                        // This is how `true` is returned from this function.
                        event.mark_as_handled();
                    }
                },
                _ => (),
            }
        } else {
            // Step 4 If the event was canceled, then
            match clipboard_event.clipboard_event_type() {
                ClipboardEventType::Copy => {
                    // Step 4.1 Call the write content to the clipboard algorithm,
                    // passing on the DataTransferItemList items, a clear-was-called flag and a types-to-clear list.
                    if let Some(clipboard_data) = clipboard_event.clipboard_data() {
                        let drag_data_store =
                            clipboard_data.data_store().expect("This shouldn't fail");
                        self.write_content_to_the_clipboard(&drag_data_store);
                    }
                },
                ClipboardEventType::Cut => {
                    // Step 4.1 Call the write content to the clipboard algorithm,
                    // passing on the DataTransferItemList items, a clear-was-called flag and a types-to-clear list.
                    if let Some(clipboard_data) = clipboard_event.clipboard_data() {
                        let drag_data_store =
                            clipboard_data.data_store().expect("This shouldn't fail");
                        self.write_content_to_the_clipboard(&drag_data_store);
                    }

                    // Step 4.2 Fire a clipboard event named clipboardchange
                    self.fire_clipboard_event(cx, &event_target, ClipboardEventType::Change);
                },
                // Step 4.1 Return false.
                ClipboardEventType::Paste => (),
                _ => (),
            }
        }

        // Step 5: Return true from the action.
        // In this case we are returning the `InputEventResult` instead of true or false.
        event.flags().into()
    }

    /// <https://www.w3.org/TR/clipboard-apis/#fire-a-clipboard-event>
    fn fire_clipboard_event(
        &self,
        cx: &mut JSContext,
        target: &EventTarget,
        clipboard_event_type: ClipboardEventType,
    ) -> DomRoot<ClipboardEvent> {
        let clipboard_event = ClipboardEvent::new(
            cx,
            self.window(),
            None,
            clipboard_event_type,
            EventBubbles::Bubbles,
            EventCancelable::Cancelable,
            None,
        );

        // Step 1 Let clear_was_called be false
        // Step 2 Let types_to_clear an empty list
        let mut drag_data_store = DragDataStore::new();

        // Step 4 let clipboard-entry be the sequence number of clipboard content, null if the OS doesn't support it.

        // Step 5 let trusted be true if the event is generated by the user agent, false otherwise
        let trusted = true;

        // Step 6 if the context is editable:
        // Step 6.2 else TODO require Selection see https://github.com/w3c/clipboard-apis/issues/70
        // Step 7
        match clipboard_event.clipboard_event_type() {
            ClipboardEventType::Copy | ClipboardEventType::Cut => {
                // Step 7.2.1
                drag_data_store.set_mode(Mode::ReadWrite);
            },
            ClipboardEventType::Paste => {
                let (callback, receiver) =
                    GenericCallback::new_blocking().expect("Could not create callback");
                self.send_to_embedder(EmbedderMsg::GetClipboardText(self.webview_id(), callback));
                let text_contents = receiver
                    .recv()
                    .map(Result::unwrap_or_default)
                    .unwrap_or_default();

                // Step 7.1.1
                drag_data_store.set_mode(Mode::ReadOnly);
                // Step 7.1.2 If trusted or the implementation gives script-generated events access to the clipboard
                if trusted {
                    // Step 7.1.2.1 For each clipboard-part on the OS clipboard:

                    // Step 7.1.2.1.1 If clipboard-part contains plain text, then
                    let data = DOMString::from(text_contents);
                    let type_ = DOMString::from_static("text/plain");
                    let _ = drag_data_store.add(Kind::Text { data, type_ });

                    // Step 7.1.2.1.2 TODO If clipboard-part represents file references, then for each file reference
                    // Step 7.1.2.1.3 TODO If clipboard-part contains HTML- or XHTML-formatted text then

                    // Step 7.1.3 Update clipboard-event-data’s files to match clipboard-event-data’s items
                    // Step 7.1.4 Update clipboard-event-data’s types to match clipboard-event-data’s items
                }
            },
            ClipboardEventType::Change | ClipboardEventType::Other(..) => (),
        }

        // Step 3
        let clipboard_event_data = DataTransfer::new(
            cx,
            self.window(),
            Rc::new(RefCell::new(Some(drag_data_store))),
        );

        // Step 8
        clipboard_event.set_clipboard_data(Some(&clipboard_event_data));

        // Step 9
        let event = clipboard_event.upcast::<Event>();
        event.set_trusted(trusted);

        // Step 10 Set event’s composed to true.
        event.set_composed(true);

        // Step 11
        event.dispatch(cx, target, false);

        DomRoot::from(clipboard_event)
    }

    /// <https://www.w3.org/TR/clipboard-apis/#write-content-to-the-clipboard>
    fn write_content_to_the_clipboard(&self, drag_data_store: &DragDataStore) {
        // Step 1
        if drag_data_store.list_len() > 0 {
            // Step 1.1 Clear the clipboard.
            self.send_to_embedder(EmbedderMsg::ClearClipboard(self.webview_id()));
            // Step 1.2
            for item in drag_data_store.iter_item_list() {
                match item {
                    Kind::Text { data, .. } => {
                        // Step 1.2.1.1 Ensure encoding is correct per OS and locale conventions
                        // Step 1.2.1.2 Normalize line endings according to platform conventions
                        // Step 1.2.1.3
                        self.send_to_embedder(EmbedderMsg::SetClipboardText(
                            self.webview_id(),
                            data.to_string(),
                        ));
                    },
                    Kind::File { .. } => {
                        // Step 1.2.2 If data is of a type listed in the mandatory data types list, then
                        // Step 1.2.2.1 Place part on clipboard with the appropriate OS clipboard format description
                        // Step 1.2.3 Else this is left to the implementation
                    },
                }
            }
        } else {
            // Step 2.1
            if drag_data_store.clear_was_called {
                // Step 2.1.1 If types-to-clear list is empty, clear the clipboard
                self.send_to_embedder(EmbedderMsg::ClearClipboard(self.webview_id()));
                // Step 2.1.2 Else remove the types in the list from the clipboard
                // As of now this can't be done with Arboard, and it's possible that will be removed from the spec
            }
        }
    }

    /// <https://w3c.github.io/editing/docs/execCommand/#additional-requirements>
    ///
    /// This function handles user-triggered editing actions inside contenteditable editing hosts.
    pub(crate) fn perform_editing_action(
        &self,
        cx: &mut JSContext,
        editing_action: &EditingAction,
    ) -> bool {
        if !servo_config::pref!(dom_exec_command_enabled) {
            return false;
        }

        match editing_action {
            EditingAction::SelectAll | EditingAction::Clipboard(_) => {
                unreachable!("Should have been handled before this point.")
            },
            EditingAction::MoveCursor(direction, motion, modify_selection) => {
                self.move_cursor_in_editing_host(cx, *direction, *motion, *modify_selection)
            },
            EditingAction::StartComposition => self.active_editing_host().is_some(),
            EditingAction::InsertCompositionText(text) => {
                if self.active_editing_host().is_none() {
                    return false;
                }
                if text.is_empty() {
                    let has_range = self
                        .selection()
                        .is_some_and(|selection| !selection.collapsed());
                    if has_range {
                        return self.exec_command_with_options(
                            cx,
                            DOMString::from_static("delete"),
                            DOMString::new(),
                            ExecCommandOptions::user_composition_update(DOMString::new()),
                        );
                    }
                    return true;
                }
                let value = DOMString::from(text.as_str());
                let handled = self.exec_command_with_options(
                    cx,
                    DOMString::from_static("inserttext"),
                    value.clone(),
                    ExecCommandOptions::user_composition_update(value),
                );
                if handled {
                    // Select the newly inserted preedit span so subsequent composition updates
                    // or the final composition commit replace it cleanly.
                    let utf16_len = text.encode_utf16().count() as u32;
                    if utf16_len > 0 &&
                        let Some(selection) = self.selection() &&
                        let Some(range) = selection.active_range(cx) &&
                        range.collapsed()
                    {
                        let end_container = range.end_container();
                        let end_offset = range.end_offset();
                        if end_container.is::<Text>() && end_offset >= utf16_len {
                            let start_offset = end_offset - utf16_len;
                            let _ = selection.SetBaseAndExtent(
                                cx,
                                &end_container,
                                start_offset,
                                &end_container,
                                end_offset,
                            );
                        }
                    }
                }
                handled
            },
            EditingAction::EndComposition(text) => {
                if self.active_editing_host().is_none() {
                    return false;
                }
                if text.is_empty() {
                    if let Some(selection) = self.selection() &&
                        selection.RangeCount() > 0
                    {
                        let _ = selection.CollapseToEnd(cx);
                    }
                    return true;
                }
                let value = DOMString::from(text.as_str());
                self.exec_command_with_options(
                    cx,
                    DOMString::from_static("inserttext"),
                    value.clone(),
                    ExecCommandOptions::user_action(Some(value)),
                )
            },
            EditingAction::InsertNewline => {
                // > When the user instructs the user agent to insert a line break inside an
                // > editing host without breaking out of the current block, such as by
                // > pressing Shift-Enter or Option-Enter while the cursor is in an editable
                // > node, the user agent must call execCommand("insertlinebreak") on the
                // > relevant document.
                self.exec_command_with_options(
                    cx,
                    DOMString::from_static("insertlinebreak"),
                    DOMString::new(),
                    ExecCommandOptions::user_action(None),
                )
            },
            EditingAction::InsertParagraph => {
                // > When the user instructs the user agent to insert a line break inside an
                // > editing host, such as by pressing the Enter key while the cursor is in an
                // > editable node, the user agent must call execCommand("insertparagraph") on
                // > the relevant document.
                self.exec_command_with_options(
                    cx,
                    DOMString::from_static("insertparagraph"),
                    DOMString::new(),
                    ExecCommandOptions::user_action(None),
                )
            },
            // > When the user instructs the user agent to delete the previous character inside an
            // > editing host, such as by pressing the Backspace key while the cursor is in an
            // > editable node, the user agent must call execCommand("delete") on the relevant
            // > document.
            EditingAction::Backspace(..) => self.exec_command_with_options(
                cx,
                DOMString::from_static("delete"),
                DOMString::new(),
                ExecCommandOptions::user_action(None),
            ),
            // > When the user instructs the user agent to delete the next character inside an
            // > editing host, such as by pressing the Delete key while the cursor is in an
            // > editable node, the user agent must call execCommand("forwarddelete") on the
            // > relevant document
            EditingAction::Delete => self.exec_command_with_options(
                cx,
                DOMString::from_static("forwarddelete"),
                DOMString::new(),
                ExecCommandOptions::user_action(None),
            ),
            // > When the user instructs the user agent to insert text inside an editing host, such
            // > as by typing on the keyboard while the cursor is in an editable node, the user
            // > agent must call execCommand("inserttext", false, value) on the relevant document,
            // > with value equal to the text the user provided.
            EditingAction::InsertText(text) => {
                let value = DOMString::from(text.as_str());
                self.exec_command_with_options(
                    cx,
                    DOMString::from_static("inserttext"),
                    value.clone(),
                    ExecCommandOptions::user_action(Some(value)),
                )
            },
        }
    }

    pub(crate) fn active_editing_host(&self) -> Option<DomRoot<Node>> {
        if let Some(host) = self
            .selection()
            .and_then(|selection| selection.composed_anchor_position())
            .and_then(|anchor| anchor.container.editing_host_of())
        {
            return Some(host);
        }
        self.focus_handler()
            .focused_area()
            .element()
            .and_then(|el| el.upcast::<Node>().editing_host_of())
    }

    fn fire_contenteditable_beforeinput_event(
        &self,
        cx: &mut JSContext,
        data: Option<&str>,
        input_type: InputEventType,
    ) -> bool {
        let Some(editing_host) = self.active_editing_host() else {
            return false;
        };
        let target_ranges = self
            .selection()
            .and_then(|selection| selection.active_range(cx))
            .map(|range| {
                vec![StaticRange::new(
                    cx,
                    self,
                    &range.start_container(),
                    range.start_offset(),
                    &range.end_container(),
                    range.end_offset(),
                )]
            })
            .unwrap_or_default();
        let mut flags = InputEventFlags::BUBBLES;
        if input_type.is_beforeinput_cancelable() {
            flags |= InputEventFlags::CANCELABLE;
        }
        if input_type.is_composing() {
            flags |= InputEventFlags::COMPOSING;
        }
        let window = self.window();
        let event = InputEvent::new_with_target_ranges(
            cx,
            window,
            None,
            atom!("beforeinput"),
            flags,
            Some(window),
            0,
            data.map(DOMString::from),
            input_type.as_str().into(),
            target_ranges,
        );
        let event = event.upcast::<Event>();
        event.set_composed(true);
        !event.fire(cx, editing_host.upcast())
    }

    fn queue_contenteditable_input_event(
        &self,
        data: Option<String>,
        input_type: InputEventType,
    ) {
        let Some(editing_host) = self.active_editing_host() else {
            return;
        };
        let target = Trusted::new(editing_host.upcast::<EventTarget>());
        self.window()
            .as_global_scope()
            .task_manager()
            .user_interaction_task_source()
            .queue(task!(fire_contenteditable_input_event: move |cx| {
                let target = target.root();
                let global = target.global();
                let window = global.as_window();
                let mut flags = InputEventFlags::BUBBLES;
                if input_type.is_composing() {
                    flags |= InputEventFlags::COMPOSING;
                }
                let event = InputEvent::new(
                    cx,
                    window,
                    None,
                    atom!("input"),
                    flags,
                    Some(window),
                    0,
                    data.map(DOMString::from),
                    input_type.as_str().into(),
                );
                let event = event.upcast::<Event>();
                event.set_composed(true);
                event.fire(cx, &target);
            }));
    }

    fn move_cursor_in_editing_host(
        &self,
        cx: &mut JSContext,
        direction: EditingDirection,
        motion: EditingMotion,
        modify_selection: ModifySelection,
    ) -> bool {
        let Some(editing_host) = self.active_editing_host() else {
            return false;
        };
        let Some(selection) = self.GetSelection(cx) else {
            return false;
        };

        // Ensure there is an active range inside the editing host.
        if selection.active_range(cx).is_none() {
            if let Some(html_host) = editing_host.downcast::<HTMLElement>() {
                let (node, offset) = html_host.initial_selection_position_for_contenteditable();
                let _ = selection.Collapse(cx, Some(&node), offset);
            } else {
                let _ = selection.Collapse(cx, Some(&editing_host), 0);
            }
            return true;
        }

        // Collapsing a non-collapsed selection on bare Left/Right arrow matches standard editors.
        if modify_selection == ModifySelection::No &&
            !selection.collapsed() &&
            matches!(motion, EditingMotion::Character | EditingMotion::Grapheme)
        {
            match direction {
                EditingDirection::Backward => {
                    let _ = selection.CollapseToStart(cx);
                },
                EditingDirection::Forward => {
                    let _ = selection.CollapseToEnd(cx);
                },
            }
            return true;
        }

        let Some(focus_node) = selection.GetFocusNode(cx) else {
            return true;
        };
        let focus_offset = selection.FocusOffset(cx);

        let model = EditableHostModel::from_editing_host(&editing_host);
        let origin = model.find_rope_index(cx.no_gc(), &focus_node, focus_offset);
        let movement = match motion {
            EditingMotion::Character => RopeMovement::Character,
            EditingMotion::Grapheme => RopeMovement::Grapheme,
            EditingMotion::Word => RopeMovement::Word,
            EditingMotion::Line => RopeMovement::Line,
            EditingMotion::LineStartOrEnd => RopeMovement::LineStartOrEnd,
            EditingMotion::Page => RopeMovement::Line,
            EditingMotion::DocumentStartOrEnd => RopeMovement::RopeStartOrEnd,
        };
        let amount = match (direction, motion) {
            (EditingDirection::Forward, EditingMotion::Page) => 28,
            (EditingDirection::Backward, EditingMotion::Page) => -28,
            (EditingDirection::Forward, _) => 1,
            (EditingDirection::Backward, _) => -1,
        };
        let target_index = model.rope.move_by(origin, movement, amount);
        let (target_node, target_offset) = model.dom_position_for_rope_index(target_index);

        match modify_selection {
            ModifySelection::Yes => {
                let _ = selection.Extend(cx, &target_node, target_offset);
            },
            ModifySelection::No => {
                let _ = selection.Collapse(cx, Some(&target_node), target_offset);
            },
        }
        true
    }

    fn handle_mousedown_event(
        &self,
        cx: &mut JSContext,
        mouse_event: &MouseEvent,
        hit_test_result: &HitTestResult,
    ) {
        assert_eq!(mouse_event.upcast::<Event>().type_(), atom!("mousedown"));

        let Some(selection) = self.GetSelection(cx) else {
            return;
        };

        if mouse_event.button() == MouseButton::Auxiliary {
            let _ = selection.Collapse(cx, None, 0);
            mouse_event.upcast::<Event>().mark_as_handled();
            return;
        }

        if mouse_event.button() != MouseButton::Primary {
            return;
        }

        let Some(action) = MouseButtonSelectionAction::from_mouse_event(mouse_event) else {
            return;
        };

        // When the hit test cannot find a suitable DOM position for selection, just
        // use the first offset within the target node of the `mousedown` event. This
        // is a reasonable place to start the selection from.
        let had_dom_position = hit_test_result.dom_position_for_selection.is_some();
        let boundary = hit_test_result
            .dom_position_for_selection
            .clone()
            .unwrap_or_else(|| RootedSelectionBoundary::start_of(&hit_test_result.node));
        let editing_host = boundary
            .container
            .editing_host_of()
            .or_else(|| hit_test_result.node.editing_host_of());
        let boundary = if let Some(ref host) = editing_host {
            normalize_boundary_for_editing_host(boundary, host, had_dom_position)
        } else {
            boundary
        };
        let (boundary, user_select_contain_node) =
            match adjust_anchor_for_user_select(cx.no_gc(), boundary.clone()) {
                Some(adjusted) => adjusted,
                // Never discard a click inside an editing host due to `user-select: none` on
                // an ancestor or wrapper; instead contain selection within the editing host.
                None if editing_host.is_some() => (boundary, editing_host.clone()),
                None => return,
            };

        let segment_data = match action {
            MouseButtonSelectionAction::MoveCursor => {
                selection.collapse_to_dom_position(cx, &boundary);
                None
            },
            MouseButtonSelectionAction::SelectRange(granularity) => self
                .window()
                .query_text_segment(
                    cx,
                    &boundary.container,
                    boundary.utf32_offset(),
                    granularity,
                )
                .map(|(start, end)| {
                    selection.set_anchor_and_focus(cx, &start, &end);
                    (granularity, start, end)
                }),
        };

        self.event_handler().install_drag_gesture(DragGesture::new(
            DragHandler::DocumentSelection(DocumentSelectionDragHandler::new(
                self,
                user_select_contain_node.as_deref(),
                segment_data.map(|(granularity, start, end)| DocumentDragSegment {
                    granularity,
                    range: SelectionRange::new_from_rooted(start, end),
                }),
            )),
        ));

        mouse_event.upcast::<Event>().mark_as_handled();
    }
}

pub(crate) enum TextControlElementEditingContext {
    TextArea(DomRoot<HTMLTextAreaElement>),
    Input(DomRoot<HTMLInputElement>),
}

impl TextControlElementEditingContext {
    fn text_control_element(&self) -> &dyn TextControlElement {
        match self {
            TextControlElementEditingContext::TextArea(text_area) => &**text_area,
            TextControlElementEditingContext::Input(input) => &**input,
        }
    }

    fn handle_mousedown_event(&self, mouse_event: &MouseEvent, hit_test_result: &HitTestResult) {
        let text_control = self.text_control_element();
        if text_control.text_input_mut().handle_mousedown_event(
            text_control.as_element(),
            mouse_event,
            hit_test_result,
        ) {
            text_control.maybe_update_shared_selection();
            mouse_event.upcast::<Event>().mark_as_handled();
        }
    }
}

pub(crate) enum EditingContext {
    TextControl(TextControlElementEditingContext),
    Document(DomRoot<Document>),
}

impl TryFrom<&Node> for EditingContext {
    type Error = ();

    fn try_from(node: &Node) -> Result<Self, Self::Error> {
        if let Some(text_area) = node.downcast::<HTMLTextAreaElement>() {
            return Ok(EditingContext::TextControl(
                TextControlElementEditingContext::TextArea(DomRoot::from_ref(text_area)),
            ));
        }
        if let Some(input) = node.downcast::<HTMLInputElement>() &&
            input.is_textual_or_password()
        {
            return Ok(EditingContext::TextControl(
                TextControlElementEditingContext::Input(DomRoot::from_ref(input)),
            ));
        }
        Err(())
    }
}

impl EditingContext {
    pub(crate) fn event_target(&self) -> DomRoot<EventTarget> {
        match self {
            EditingContext::TextControl(element) => match element {
                TextControlElementEditingContext::TextArea(text_area) => {
                    DomRoot::from_ref(text_area.upcast())
                },
                TextControlElementEditingContext::Input(input) => DomRoot::from_ref(input.upcast()),
            },
            EditingContext::Document(document) => {
                document.event_handler().target_for_events_following_focus()
            },
        }
    }

    pub(crate) fn document(&self) -> DomRoot<Document> {
        match self {
            EditingContext::TextControl(element) => match element {
                TextControlElementEditingContext::TextArea(element) => element.owner_document(),
                TextControlElementEditingContext::Input(element) => element.owner_document(),
            },
            EditingContext::Document(document) => document.clone(),
        }
    }

    pub(crate) fn selection_content(&self, cx: &mut JSContext) -> Option<String> {
        match self {
            EditingContext::TextControl(element) => element
                .text_control_element()
                .text_input()
                .selection_content(),
            EditingContext::Document(document) => document
                .selection()
                .map(|selection| selection.Stringifier(cx).to_string())
                .filter(|selection| !selection.is_empty()),
        }
    }

    pub(crate) fn has_uncollapsed_selection(&self) -> bool {
        match self {
            EditingContext::TextControl(element) => {
                element.text_control_element().has_uncollapsed_selection()
            },
            EditingContext::Document(document) => document
                .selection()
                .is_some_and(|selection| !selection.collapsed()),
        }
    }

    pub(crate) fn has_selectable_text(&self) -> bool {
        match self {
            EditingContext::TextControl(element) => {
                element.text_control_element().has_selectable_text()
            },
            EditingContext::Document(..) => true,
        }
    }

    pub(crate) fn has_selection_or_cursor(&self) -> bool {
        match self {
            EditingContext::TextControl(..) => true,
            EditingContext::Document(document) => document
                .selection()
                .is_some_and(|selection| selection.RangeCount() > 0),
        }
    }

    pub(crate) fn copying_enabled(&self) -> bool {
        match self {
            EditingContext::TextControl(element) => {
                !element.text_control_element().is_password_field()
            },
            EditingContext::Document(..) => true,
        }
    }

    pub(crate) fn cutting_enabled(&self) -> bool {
        // `pasting_enabled` ensures that the editable content can be modified, which is necessary
        // for cutting text.
        self.copying_enabled() && self.pasting_enabled()
    }

    pub(crate) fn pasting_enabled(&self) -> bool {
        match self {
            EditingContext::TextControl(element) => {
                !element.text_control_element().read_only_or_disabled()
            },
            EditingContext::Document(document) => {
                servo_config::pref!(dom_exec_command_enabled) &&
                    document.active_editing_host().is_some()
            },
        }
    }

    pub(crate) fn remove_the_contents_of_the_selection(&self, cx: &mut JSContext) {
        match self {
            EditingContext::TextControl(element) => {
                element
                    .text_control_element()
                    .remove_the_contents_of_the_selection(cx);
            },
            EditingContext::Document(document) => {
                document.exec_command_with_options(
                    cx,
                    DOMString::from_static("delete"),
                    DOMString::new(),
                    ExecCommandOptions::without_input_events(),
                );
            },
        }
    }

    /// Returns true if and only if the cut should be canceled.
    pub(crate) fn fire_cut_beforeinput_event(&self, cx: &mut JSContext) -> bool {
        match self {
            EditingContext::TextControl(element) => element
                .text_control_element()
                .fire_beforeinput_event(cx, None, InputEventType::DeleteByCut),
            EditingContext::Document(document) => document.fire_contenteditable_beforeinput_event(
                cx,
                None,
                InputEventType::DeleteByCut,
            ),
        }
    }

    /// Returns true if and only if the paste should be canceled.
    pub(crate) fn fire_paste_beforeinput_event(&self, cx: &mut JSContext, text: &str) -> bool {
        match self {
            EditingContext::TextControl(element) => element
                .text_control_element()
                .fire_beforeinput_event(cx, Some(text), InputEventType::InsertFromPaste),
            EditingContext::Document(document) => document.fire_contenteditable_beforeinput_event(
                cx,
                Some(text),
                InputEventType::InsertFromPaste,
            ),
        }
    }

    pub(crate) fn fire_cut_events(&self) {
        match self {
            EditingContext::TextControl(element) => {
                element
                    .text_control_element()
                    .queue_input_event(None, InputEventType::DeleteByCut);
            },
            EditingContext::Document(document) => {
                document.queue_contenteditable_input_event(None, InputEventType::DeleteByCut);
            },
        }
    }

    pub(crate) fn insert_content(&self, cx: &mut JSContext, text_content: &str) {
        match self {
            EditingContext::TextControl(element) => {
                element
                    .text_control_element()
                    .insert_content(cx, text_content);
            },
            EditingContext::Document(document) => {
                let normalized = text_content.replace("\r\n", "\n").replace('\r', "\n");
                document.exec_command_with_options(
                    cx,
                    DOMString::from_static("inserttext"),
                    DOMString::from(normalized),
                    ExecCommandOptions::without_input_events(),
                );
            },
        }
    }

    pub(crate) fn fire_paste_events(&self, text_content: &str) {
        match self {
            EditingContext::TextControl(element) => {
                element.text_control_element().queue_input_event(
                    Some(text_content.to_owned()),
                    InputEventType::InsertFromPaste,
                );
            },
            EditingContext::Document(document) => {
                document.queue_contenteditable_input_event(
                    Some(text_content.to_owned()),
                    InputEventType::InsertFromPaste,
                );
            },
        }
    }

    pub(crate) fn select_all(&self, cx: &mut JSContext) {
        match self {
            EditingContext::TextControl(element) => element.text_control_element().select_all(),
            EditingContext::Document(document) => {
                let Some(selection) = document.GetSelection(cx) else {
                    return;
                };
                if let Some(editing_host) = document.active_editing_host() {
                    let _ = selection.SelectAllChildren(cx, &editing_host);
                    return;
                }
                if let Some(node) = document
                    .GetBody()
                    .map(DomRoot::upcast::<Node>)
                    .or_else(|| document.GetDocumentElement().map(DomRoot::upcast::<Node>))
                {
                    let _ = selection.SelectAllChildren(cx, &node);
                }
            },
        }
    }

    pub(crate) fn perform_editing_action(&self, cx: &mut JSContext, action: EditingAction) -> bool {
        if let Some(node) = self.event_target().downcast::<Node>() {
            // A previous event listener, such as keydown or beforeinput, might have
            // hidden the event target. So we should re-check the layout and see if
            // the node is still being rendered before performing an editing action
            // on it.
            node.owner_window().layout_reflow(cx, QueryMsg::StyleQuery);
            if !node.is_being_rendered_or_delegates_rendering(None) {
                return false;
            }
        }

        // A couple editing actions can be performed via the external interface of
        // `EditingContext`. If that's the case we want to do that so that the same
        // code path is used regardless of how the action was executed.
        if let EditingAction::Clipboard(clipboard_action) = action {
            return self
                .document()
                .handle_clipboard_action(cx, self, clipboard_action)
                .contains(InputEventResult::Consumed);
        }

        if let EditingAction::SelectAll = action {
            self.select_all(cx);
            return true;
        }

        match self {
            EditingContext::TextControl(element) => element
                .text_control_element()
                .perform_editing_action(cx, action),
            EditingContext::Document(document) => document.perform_editing_action(cx, &action),
        }
    }

    pub(crate) fn handle_mousedown_event(
        &self,
        cx: &mut JSContext,
        mouse_event: &MouseEvent,
        hit_test_result: &HitTestResult,
    ) {
        match self {
            EditingContext::TextControl(element) => {
                element.handle_mousedown_event(mouse_event, hit_test_result)
            },
            EditingContext::Document(document) => {
                document.handle_mousedown_event(cx, mouse_event, hit_test_result)
            },
        }
    }
}

pub(crate) fn editing_action_from_keyboard_event(
    event: &KeyboardTypesEvent,
) -> Option<EditingAction> {
    let mut modifiers = event.modifiers;
    if let Some(action) = ShortcutMatcher::new(event.state, event.key.clone(), modifiers)
        .shortcut(CMD_OR_CONTROL, 'A', || Some(EditingAction::SelectAll))
        .shortcut(CMD_OR_CONTROL, 'C', || {
            Some(EditingAction::Clipboard(ClipboardAction::Copy))
        })
        .shortcut(CMD_OR_CONTROL, 'X', || {
            Some(EditingAction::Clipboard(ClipboardAction::Cut))
        })
        .shortcut(CMD_OR_CONTROL, 'V', || {
            Some(EditingAction::Clipboard(ClipboardAction::Paste))
        })
        // TODO: Figure out if the bit about Option+Enter works and whether or not this
        //       ends up providing the correct behavior on Mac. (i.e. whether or not
        //       Shift should be accepted in addition to Option.)
        .shortcut(Modifiers::SHIFT, Key::Named(NamedKey::Enter), || {
            Some(EditingAction::InsertNewline)
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::Enter), || {
            Some(EditingAction::InsertParagraph)
        })
        .otherwise(|| None)
        .flatten()
    {
        return Some(action);
    };

    let update_selection = if modifiers.contains(Modifiers::SHIFT) {
        ModifySelection::Yes
    } else {
        ModifySelection::No
    };
    modifiers.remove(Modifiers::SHIFT);

    ShortcutMatcher::new(KeyState::Down, event.key.clone(), modifiers)
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::ArrowLeft), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::Grapheme,
                update_selection,
            ))
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::ArrowRight), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Forward,
                EditingMotion::Grapheme,
                update_selection,
            ))
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::ArrowUp), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::Line,
                update_selection,
            ))
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::ArrowDown), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Forward,
                EditingMotion::Line,
                update_selection,
            ))
        })
        .shortcut(Modifiers::CONTROL | Modifiers::ALT, 'B', || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::Word,
                update_selection,
            ))
        })
        .shortcut(ALT_OR_CONTROL, Key::Named(NamedKey::ArrowLeft), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::Word,
                update_selection,
            ))
        })
        .shortcut(Modifiers::CONTROL | Modifiers::ALT, 'F', || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Forward,
                EditingMotion::Word,
                update_selection,
            ))
        })
        .shortcut(ALT_OR_CONTROL, Key::Named(NamedKey::ArrowRight), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Forward,
                EditingMotion::Word,
                update_selection,
            ))
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::Home), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::LineStartOrEnd,
                update_selection,
            ))
        })
        .optional_shortcut(cfg!(target_os = "macos"), Modifiers::CONTROL, 'A', || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::LineStartOrEnd,
                update_selection,
            ))
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::End), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Forward,
                EditingMotion::LineStartOrEnd,
                update_selection,
            ))
        })
        .optional_shortcut(cfg!(target_os = "macos"), Modifiers::CONTROL, 'E', || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::LineStartOrEnd,
                update_selection,
            ))
        })
        .optional_shortcut(
            cfg!(target_os = "macos"),
            Modifiers::META,
            Key::Named(NamedKey::ArrowLeft),
            || {
                Some(EditingAction::MoveCursor(
                    EditingDirection::Backward,
                    EditingMotion::LineStartOrEnd,
                    update_selection,
                ))
            },
        )
        .optional_shortcut(
            cfg!(target_os = "macos"),
            Modifiers::META,
            Key::Named(NamedKey::ArrowRight),
            || {
                Some(EditingAction::MoveCursor(
                    EditingDirection::Forward,
                    EditingMotion::LineStartOrEnd,
                    update_selection,
                ))
            },
        )
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::PageUp), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Backward,
                EditingMotion::Page,
                update_selection,
            ))
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::PageDown), || {
            Some(EditingAction::MoveCursor(
                EditingDirection::Forward,
                EditingMotion::Page,
                update_selection,
            ))
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::Delete), || {
            Some(EditingAction::Delete)
        })
        .shortcut(Modifiers::empty(), Key::Named(NamedKey::Backspace), || {
            Some(EditingAction::Backspace(EditingMotion::Grapheme))
        })
        .shortcut(ALT_OR_CONTROL, Key::Named(NamedKey::Backspace), || {
            Some(EditingAction::Backspace(EditingMotion::Word))
        })
        .optional_shortcut(
            cfg!(target_os = "macos"),
            Modifiers::META,
            Key::Named(NamedKey::Backspace),
            || Some(EditingAction::Backspace(EditingMotion::Line)),
        )
        .otherwise(|| match &event.key {
            Key::Character(character) if modifiers.is_empty() => {
                Some(EditingAction::InsertText(character.to_string()))
            },
            _ => None,
        })
        .flatten()
}

pub(crate) fn editing_action_from_composition_event(event: &CompositionEvent) -> EditingAction {
    match event.state {
        CompositionState::Start => EditingAction::StartComposition,
        CompositionState::Update => EditingAction::InsertCompositionText(event.data.to_string()),
        CompositionState::End => EditingAction::EndComposition(event.data.to_string()),
    }
}

fn is_void_selection_container(node: &Node) -> bool {
    node.is::<HTMLBRElement>() ||
        node.is::<HTMLHRElement>() ||
        node.is::<HTMLImageElement>() ||
        node.is::<HTMLInputElement>() ||
        node.is::<HTMLTextAreaElement>()
}

/// Normalizes a click-derived selection boundary inside an editing host so that:
/// - Void targets like `<br>` map to `(parent, index_of_void)` instead of trapping the caret.
/// - Clicking an empty container area of the editing host (e.g. `<div contenteditable><p><br></p></div>`
///   without a text hit-test) descends into the initial editable block position `(<p>, 0)`.
/// - Clicking a block whose sole child is a placeholder `<br>` clamps offset to `0`.
fn normalize_boundary_for_editing_host(
    mut boundary: RootedSelectionBoundary,
    host: &Node,
    had_dom_position: bool,
) -> RootedSelectionBoundary {
    if is_void_selection_container(&boundary.container) {
        if let Some(parent) = boundary.container.GetParentNode() &&
            host.is_inclusive_ancestor_of(&parent)
        {
            boundary =
                RootedSelectionBoundary::new_with_utf16_offset(parent, boundary.container.index());
        } else {
            boundary = RootedSelectionBoundary::start_of(host);
        }
    }

    if !had_dom_position &&
        &*boundary.container == host &&
        boundary.offset == 0 &&
        let Some(html_host) = host.downcast::<HTMLElement>()
    {
        let (node, offset) = html_host.initial_selection_position_for_contenteditable();
        boundary = RootedSelectionBoundary::new_with_utf16_offset(node, offset);
    }

    if (boundary.container.is_block_node() || &*boundary.container == host) &&
        boundary.container.children_count() == 1 &&
        boundary
            .container
            .GetFirstChild()
            .is_some_and(|child| child.is::<HTMLBRElement>()) &&
        boundary.offset > 0
    {
        boundary.offset = 0;
    }

    boundary
}

struct EditableRun {
    node: DomRoot<Node>,
    node_utf8_start: usize,
    line_utf8_start: usize,
    line_utf8_end: usize,
}

struct EditableLine {
    text: String,
    runs: Vec<EditableRun>,
    empty_boundary: (DomRoot<Node>, u32),
}

impl EditableLine {
    fn empty(node: &Node, offset: u32) -> Self {
        Self {
            text: String::new(),
            runs: Vec::new(),
            empty_boundary: (DomRoot::from_ref(node), offset),
        }
    }
}

struct EditableHostModel {
    lines: Vec<EditableLine>,
    rope: Rope,
}

impl EditableHostModel {
    fn from_editing_host(host: &Node) -> Self {
        let mut lines = Vec::new();
        let mut current_line_has_content = false;
        Self::collect_lines(host, host, &mut lines, &mut current_line_has_content);
        if lines.is_empty() {
            lines.push(EditableLine::empty(host, 0));
        }
        let joined = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let rope = Rope::new(joined);
        Self { lines, rope }
    }

    fn collect_lines(
        container: &Node,
        host: &Node,
        lines: &mut Vec<EditableLine>,
        current_line_has_content: &mut bool,
    ) {
        for child in container.children() {
            if child
                .downcast::<HTMLElement>()
                .is_some_and(|el| el.ContentEditable().str() == "false")
            {
                continue;
            }

            if let Some(text) = child.downcast::<Text>() {
                if lines.is_empty() {
                    lines.push(EditableLine::empty(container, child.index()));
                }
                let data = text.data();
                let mut node_byte_cursor = 0usize;
                let mut utf16_cursor = 0u32;
                for (segment_idx, segment) in data.split('\n').enumerate() {
                    if segment_idx > 0 {
                        // Advance past the '\n' separator.
                        node_byte_cursor += 1;
                        utf16_cursor += 1;
                        lines.push(EditableLine::empty(&child, utf16_cursor));
                    }
                    let line = lines.last_mut().expect("at least one line");
                    let line_utf8_start = line.text.len();
                    line.text.push_str(segment);
                    let line_utf8_end = line.text.len();
                    line.runs.push(EditableRun {
                        node: child.clone(),
                        node_utf8_start: node_byte_cursor,
                        line_utf8_start,
                        line_utf8_end,
                    });
                    node_byte_cursor += segment.len();
                    utf16_cursor += segment.encode_utf16().count() as u32;
                }
                *current_line_has_content = true;
                continue;
            }

            if child.is::<HTMLBRElement>() {
                if lines.is_empty() {
                    lines.push(EditableLine::empty(container, child.index()));
                }
                let is_trailing_block_br = child.GetNextSibling().is_none() &&
                    (container.is_block_node() || container == host);
                if !is_trailing_block_br {
                    lines.push(EditableLine::empty(container, child.index() + 1));
                    *current_line_has_content = false;
                } else if !*current_line_has_content {
                    if let Some(last) = lines.last_mut() {
                        last.empty_boundary = (DomRoot::from_ref(container), child.index());
                    }
                    *current_line_has_content = true;
                }
                continue;
            }

            if child.is_block_node() {
                if lines.is_empty() || *current_line_has_content {
                    lines.push(EditableLine::empty(&child, 0));
                    *current_line_has_content = false;
                } else if let Some(last) = lines.last_mut() {
                    last.empty_boundary = (child.clone(), 0);
                }
                Self::collect_lines(&child, host, lines, current_line_has_content);
                *current_line_has_content = true;
                continue;
            }

            Self::collect_lines(&child, host, lines, current_line_has_content);
        }
    }

    fn find_rope_index(&self, no_gc: &NoGC, focus_node: &Node, focus_offset: u32) -> RopeIndex {
        if let Some(text) = focus_node.downcast::<Text>() {
            let focus_byte = utf16_offset_to_utf8(&text.data(), focus_offset);
            for (line_idx, line) in self.lines.iter().enumerate() {
                for run in &line.runs {
                    if &*run.node == focus_node {
                        let run_len = run.line_utf8_end - run.line_utf8_start;
                        let run_node_end = run.node_utf8_start + run_len;
                        if focus_byte >= run.node_utf8_start && focus_byte <= run_node_end {
                            return RopeIndex::new(
                                line_idx,
                                run.line_utf8_start + (focus_byte - run.node_utf8_start),
                            );
                        }
                    }
                }
            }
        }

        for (line_idx, line) in self.lines.iter().enumerate() {
            if line.runs.is_empty() {
                if matches!(
                    bp_position(
                        no_gc,
                        focus_node,
                        focus_offset,
                        &line.empty_boundary.0,
                        line.empty_boundary.1,
                    ),
                    Ordering::Less | Ordering::Equal
                ) {
                    return RopeIndex::new(line_idx, 0);
                }
            } else {
                for run in &line.runs {
                    if matches!(
                        bp_position(no_gc, focus_node, focus_offset, &run.node, 0),
                        Ordering::Less | Ordering::Equal
                    ) {
                        return RopeIndex::new(line_idx, run.line_utf8_start);
                    }
                    if bp_position(no_gc, focus_node, focus_offset, &run.node, run.node.len()) ==
                        Ordering::Less
                    {
                        return RopeIndex::new(line_idx, run.line_utf8_end);
                    }
                }
            }
        }

        let last_line = self.lines.len().saturating_sub(1);
        RopeIndex::new(last_line, self.lines[last_line].text.len())
    }

    fn dom_position_for_rope_index(&self, index: RopeIndex) -> (DomRoot<Node>, u32) {
        let line_idx = index.line.min(self.lines.len().saturating_sub(1));
        let line = &self.lines[line_idx];
        let byte_offset = index.code_point.min(line.text.len());
        if line.runs.is_empty() {
            return line.empty_boundary.clone();
        }
        let run = line
            .runs
            .iter()
            .find(|run| byte_offset <= run.line_utf8_end)
            .unwrap_or_else(|| line.runs.last().expect("runs non-empty"));
        let run_len = run.line_utf8_end - run.line_utf8_start;
        let rel_byte = byte_offset.saturating_sub(run.line_utf8_start).min(run_len);
        let node_byte = run.node_utf8_start + rel_byte;
        let utf16_offset = run
            .node
            .downcast::<Text>()
            .map(|text| {
                let data = text.data();
                data.get(..node_byte)
                    .map(|prefix| prefix.encode_utf16().count() as u32)
                    .unwrap_or_else(|| run.node.len())
            })
            .unwrap_or(0);
        (run.node.clone(), utf16_offset)
    }
}

fn utf16_offset_to_utf8(s: &str, utf16_offset: u32) -> usize {
    let mut remaining = utf16_offset as usize;
    for (byte_idx, ch) in s.char_indices() {
        if remaining == 0 {
            return byte_idx;
        }
        let len16 = ch.len_utf16();
        if remaining < len16 {
            return byte_idx;
        }
        remaining -= len16;
    }
    s.len()
}
