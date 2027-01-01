/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use js::context::JSContext;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::document::Document;
use crate::dom::html::htmlheadelement::HTMLHeadElement;
use crate::dom::node::{Node, NodeTraits};
use crate::realms::enter_auto_realm;

/// Runs the embedder's user scripts when a document's `<head>` becomes connected.
///
/// This is called from `HTMLHeadElement::post_connection_steps`, which `Node::insert`
/// dispatches through a delayed task that runs as soon as the last script and layout blocker
/// of the insertion is removed. The scripts therefore run synchronously at that point, and
/// never inside a `bind_to_tree` walk or while a blocker is held, so content JS may query
/// layout and mutate the DOM without tripping the "not in a stable state" assertions.
pub(crate) fn load_script(cx: &mut JSContext, head: &HTMLHeadElement) {
    let node = head.upcast::<Node>();
    if !node.is_connected() || !node.is_in_a_document_tree() {
        return;
    }

    let document = head.owner_document();

    // `Node::insert` dispatches post-connection steps for every connected node of the inserted
    // subtree, so this can also be reached for a `<head>` that was moved somewhere else. Only the
    // document's own `<head>` may install the embedder's scripts.
    if !document.GetHead().is_some_and(|current| std::ptr::eq(&*current, head)) {
        return;
    }

    run_user_scripts(cx, &document);
}

fn run_user_scripts(cx: &mut JSContext, document: &Document) {
    let userscripts = document.window().userscripts().to_owned();
    if userscripts.is_empty() {
        return;
    }

    // A user script may move or re-insert `<head>`, which dispatches the post-connection steps
    // again, but the embedder's scripts have to run at most once per document.
    if !document.claim_userscript_execution() {
        return;
    }

    let global_scope = document.window().as_global_scope();
    let mut realm = enter_auto_realm(cx, global_scope);
    let cx = &mut realm.current_realm();

    for user_script in userscripts {
        let filename = user_script
            .source_file()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
        if let Err(error) = global_scope.evaluate_js_on_global(
            cx,
            user_script.script().as_str().into(),
            &filename,
            None,
            None,
        ) {
            error!("Failed to run an embedder user script: {error:?}");
        }
    }
}