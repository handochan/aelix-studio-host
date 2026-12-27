use serde_json::json;

use super::*;
use crate::protocol::acp_relay::test_peer::{NOTIFY, Peer};

/// An update of the parent's card for one child.
fn card(epoch: &str, id: &str, end: Option<&str>) -> Value {
    let mut child = json!({"id":id,"epoch":epoch,"seq":1,"event":"state"});
    if let Some(end) = end {
        child["end"] = json!(end);
    }
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{
        "sessionUpdate":"tool_call_update","toolCallId":"call","_meta":{"aelix/child":child}}}})
}

fn activity(peer: &Peer, payload: Value) -> Value {
    json!({"jsonrpc":"2.0","method":ACTIVITY,"params":{
        "sessionId":"s","bindingId":peer.relay.binding_id().unwrap(),"payload":payload}})
}

#[test]
fn a_child_runs_until_its_card_or_the_activity_shows_its_end() {
    let peer = Peer::connected(&[NOTIFY, ACTIVITY]);
    peer.open(&[NOTIFY, ACTIVITY]);
    assert_eq!(peer.relay.background_work(), 0);
    peer.says(card("e1", "sub-a", None));
    peer.says(activity(
        &peer,
        json!({"epoch":"e1","children":[{"id":"sub-b","state":"running","end":null}]}),
    ));
    assert_eq!(peer.relay.background_work(), 2);
    assert_eq!(peer.relay.only_children_run(), peer.relay.binding_id());
    peer.says(card("e1", "sub-a", Some("completed")));
    // A frame that was still on its way does not revive it.
    peer.says(card("e1", "sub-a", None));
    assert_eq!(peer.relay.background_work(), 1);
    peer.says(activity(&peer, json!({"epoch":"e1","resync":true})));
    assert_eq!(peer.relay.background_work(), 1);
    peer.says(activity(
        &peer,
        json!({"epoch":"e1","children":[{"id":"sub-b","state":"stopped","end":"stopped"}]}),
    ));
    assert_eq!(peer.relay.background_work(), 0);
    assert!(peer.relay.only_children_run().is_none());
}

#[test]
fn another_worker_or_binding_has_none_of_the_former_children() {
    let peer = Peer::connected(&[NOTIFY, ACTIVITY]);
    peer.open(&[NOTIFY, ACTIVITY]);
    peer.says(card("e1", "sub-a", None));
    // The first word of a new epoch can be a hint without rows.
    peer.says(activity(&peer, json!({"epoch":"e2","resync":true})));
    assert_eq!(peer.relay.background_work(), 0);
    peer.says(card("e2", "sub-a", None));
    // The last frames of the old epoch arrive late.
    peer.says(card("e1", "sub-a", Some("stopped")));
    peer.says(card("e1", "sub-old", None));
    assert_eq!(peer.relay.background_work(), 1);
    peer.open(&[NOTIFY, ACTIVITY]);
    assert_eq!(peer.relay.background_work(), 0);
    peer.says(card("e2", "sub-a", None));
    peer.relay.invalidate();
    assert_eq!(peer.relay.background_work(), 0);
}

#[test]
fn a_complete_list_corrects_a_lost_end() {
    let peer = Peer::subscribed();
    for id in ["sub-a", "sub-b"] {
        peer.says(card("e1", id, None));
    }
    let binding = peer.relay.binding_id().unwrap();
    let running = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<HashSet<_>>();
    peer.relay.children_listed("another", "e1", &running(&[]));
    assert_eq!(peer.relay.background_work(), 2);
    peer.relay.children_listed(&binding, "e1", &running(&["sub-b"]));
    assert_eq!(peer.relay.background_work(), 1);
    // It names a child that the Host had missed. One that ended while the
    // list was on its way stays ended.
    peer.says(card("e1", "sub-b", Some("completed")));
    peer.relay
        .children_listed(&binding, "e1", &running(&["sub-b", "sub-c"]));
    assert_eq!(peer.relay.background_work(), 1);
    // The worker was replaced without a word about its children.
    peer.relay.children_listed(&binding, "e2", &running(&[]));
    assert_eq!(peer.relay.background_work(), 0);
}

#[test]
fn only_a_session_with_subscribers_counts_children() {
    let peer = Peer::connected(&[]);
    peer.open(&[]);
    peer.says(card("e1", "sub-a", None));
    assert_eq!(peer.relay.background_work(), 0);
}

#[test]
fn known_children_are_bounded() {
    let mut children = Children::default();
    for n in 0..MAX_KNOWN + 8 {
        children.note("e", &json!({"id":n.to_string()}));
    }
    assert_eq!(children.running(), MAX_KNOWN);
    children.note("e", &json!({"id":"0","end":"completed"}));
    children.note("e", &json!({"id":"next"}));
    assert_eq!((children.running(), children.known.len()), (MAX_KNOWN, MAX_KNOWN));
}
