// Included into `tests` of `devices_net`, which has the nodes and the helpers.
use crate::remote::account::{commit, comparison_code, new_nonce, Role};

/// What the two people see, and what they decide by comparing.
#[derive(Default)]
pub(super) struct Screens {
    host: Mutex<Option<String>>,
    joiner: Mutex<Option<String>>,
}

async fn other_screen(slot: &Mutex<Option<String>>) -> Option<String> {
    for _ in 0..300 {
        if let Some(code) = slot.lock().clone() {
            return Some(code);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

/// The person at the computer in the group: says yes when both screens agree
/// and they want it.
pub(super) fn open_for(node: &Node, listed: &[&Node], screens: &Arc<Screens>, want: bool) {
    node.devices.gate.set_open(true);
    node.devices
        .gate
        .set_allowed(listed.iter().map(|n| n.endpoint.id().to_string()));
    let screens = screens.clone();
    node.devices.gate.set_asker(Arc::new(move |_name, code| {
        let screens = screens.clone();
        Box::pin(async move {
            *screens.host.lock() = Some(code.clone());
            want && other_screen(&screens.joiner).await.as_deref() == Some(code.as_str())
        })
    }));
}

/// The person at the new computer.
pub(super) fn looking(screens: &Arc<Screens>) -> Compare {
    let screens = screens.clone();
    Arc::new(move |code| {
        let screens = screens.clone();
        Box::pin(async move {
            *screens.joiner.lock() = Some(code.clone());
            other_screen(&screens.host).await.as_deref() == Some(code.as_str())
        })
    })
}

pub(super) async fn ask(new: &Node, host: &Node, compare: &Compare) -> Result<(), String> {
    join_by_account(
        &new.endpoint,
        address(&host.endpoint),
        &new.own,
        &new.devices,
        compare,
    )
    .await
}

#[tokio::test]
async fn two_people_compare_the_code_and_one_group_results() {
    let (a, c) = paired().await;
    let b = node("gamma", 3).await;
    let screens = Arc::new(Screens::default());
    open_for(&a, &[&b], &screens, true);
    ask(&b, &a, &looking(&screens)).await.unwrap();
    let shown = screens.host.lock().clone().unwrap();
    assert_eq!(shown.len(), 7);
    assert_eq!(Some(shown), screens.joiner.lock().clone());
    assert!(b.devices.in_group() && a.knows(&b) && b.knows(&a));
    // The group is the one of the computer that said yes.
    assert_eq!(names(&b), ["alpha", "beta", "gamma"]);
    assert!(b.knows(&c));
    assert_eq!(a.asked.lock().len(), 1, "only the first pairing asked");
}

#[tokio::test]
async fn a_computer_that_is_not_listed_is_told_nothing() {
    let (a, _c) = paired().await;
    let b = node("gamma", 3).await;
    let screens = Arc::new(Screens::default());
    // Signed in, but the server does not list the asker.
    open_for(&a, &[], &screens, true);
    assert!(ask(&b, &a, &looking(&screens)).await.is_err());
    assert!(screens.host.lock().is_none(), "nobody was asked");
    // Not signed in at all.
    a.devices.gate.set_open(false);
    assert!(ask(&b, &a, &looking(&screens)).await.is_err());
    assert!(!b.devices.in_group() && !a.knows(&b));
}

#[tokio::test]
async fn either_person_can_say_no() {
    let (a, _c) = paired().await;
    let b = node("gamma", 3).await;
    let screens = Arc::new(Screens::default());
    open_for(&a, &[&b], &screens, false);
    assert_eq!(
        ask(&b, &a, &looking(&screens)).await,
        Err("declined".into())
    );
    assert!(!b.devices.in_group() && !a.knows(&b));
    // The person at the new computer says the codes differ.
    let screens = Arc::new(Screens::default());
    open_for(&a, &[&b], &screens, true);
    let never: Compare = Arc::new(|_| Box::pin(async { false }));
    assert_eq!(ask(&b, &a, &never).await, Err("codes_differ".into()));
    assert!(!b.devices.in_group() && !a.knows(&b));
}

#[tokio::test]
async fn a_server_that_swaps_the_endpoint_ids_is_seen_by_the_codes() {
    let (a, _c) = paired().await;
    let (b, mallory) = (node("gamma", 3).await, node("mallory", 4).await);
    // The server tells b that mallory is the computer to ask, and tells a
    // that mallory is on the account. Mallory says yes to everything, and asks
    // a at the same time. The people read the screens of b and a.
    let (on_a, on_b) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)));
    a.devices.gate.set_open(true);
    a.devices
        .gate
        .set_allowed([mallory.endpoint.id().to_string()]);
    let (shown, seen) = (on_a.clone(), on_b.clone());
    a.devices.gate.set_asker(Arc::new(move |_name, code| {
        let (shown, seen) = (shown.clone(), seen.clone());
        Box::pin(async move {
            *shown.lock() = Some(code.clone());
            other_screen(&seen).await.as_deref() == Some(code.as_str())
        })
    }));
    let anything = Arc::new(Screens::default());
    open_for(&mallory, &[&b], &anything, true);
    anything.joiner.lock().clone_from(&Some(String::new()));
    let sure: Compare = Arc::new(|_| Box::pin(async { true }));
    let b_looks: Compare = {
        let (shown, seen) = (on_a.clone(), on_b.clone());
        Arc::new(move |code| {
            let (shown, seen) = (shown.clone(), seen.clone());
            Box::pin(async move {
                *seen.lock() = Some(code.clone());
                other_screen(&shown).await.as_deref() == Some(code.as_str())
            })
        })
    };
    let (from_mallory, from_b) =
        tokio::join!(ask(&mallory, &a, &sure), ask(&b, &mallory, &b_looks));
    assert!(from_mallory.is_err() && from_b.is_err());
    assert!(
        on_a.lock().is_some() && on_b.lock().is_some(),
        "both were shown a code"
    );
    assert_ne!(*on_a.lock(), *on_b.lock(), "the two sessions differ");
    assert!(!a.knows(&mallory) && !a.knows(&b));
    assert!(!b.devices.in_group() && !mallory.devices.in_group());
}

#[tokio::test]
async fn nobody_can_pick_a_value_after_seeing_the_other() {
    let (a, _c) = paired().await;
    let b = node("gamma", 3).await;
    let screens = Arc::new(Screens::default());
    open_for(&a, &[&b], &screens, true);
    // A joiner that commits to one value and reveals another is refused.
    let connection = link::dial_with(&b.endpoint, address(&a.endpoint), DEVICES_ALPN)
        .await
        .unwrap();
    let (mut tx, mut rx) = connection.open_bi().await.unwrap();
    let (me, host) = (b.endpoint.id(), a.endpoint.id());
    let committed = new_nonce().unwrap();
    let hello = Msg::AccountHello {
        name: "gamma".into(),
        commit: commit(Role::Joiner, &committed, &me, &host),
    };
    put(&mut tx, &hello).await.unwrap();
    assert!(matches!(
        next(&mut rx, MAX_HANDSHAKE_LEN).await.unwrap(),
        Msg::AccountCommit { .. }
    ));
    let other = new_nonce().unwrap();
    let reveal = Msg::AccountReveal {
        nonce: other.to_vec(),
    };
    put(&mut tx, &reveal).await.unwrap();
    let answer = next(&mut rx, MAX_HANDSHAKE_LEN).await.unwrap();
    assert!(matches!(answer, Msg::Refused { reason } if reason == "bad_reveal"));
    assert!(screens.host.lock().is_none(), "nobody was asked");
    connection.close(0u32.into(), b"done");
    // The code changes with every id and every value.
    let n = new_nonce().unwrap();
    assert_ne!(
        comparison_code(&me, &host, &n, &other),
        comparison_code(&me, &b.endpoint.id(), &n, &other)
    );
}

#[tokio::test]
async fn pairing_codes_still_work_beside_the_gate() {
    let (a, c) = paired().await;
    let b = node("gamma", 3).await;
    a.devices.gate.set_open(true);
    // With the gate open and no code shown, a pairing hello gets no answer.
    let shown = {
        let connection = link::dial_with(&b.endpoint, address(&a.endpoint), DEVICES_ALPN)
            .await
            .unwrap();
        let (mut tx, mut rx) = connection.open_bi().await.unwrap();
        let hello = Msg::PairHello {
            name: "gamma".into(),
            pake: vec![1; 33],
        };
        put(&mut tx, &hello).await.unwrap();
        let answer = next(&mut rx, MAX_HANDSHAKE_LEN).await;
        connection.close(0u32.into(), b"done");
        answer.is_ok()
    };
    assert!(!shown, "a stranger learns nothing about pairing");
    let code = a.code();
    b.join(&code, &a).await.unwrap();
    assert!(a.knows(&b) && c.knows(&a));
}

#[tokio::test]
async fn signing_out_leaves_the_group_alone() {
    let (a, c) = paired().await;
    a.devices.gate.set_open(true);
    a.devices.gate.set_open(false);
    assert!(a.knows(&c) && c.knows(&a) && a.devices.in_group());
    assert_eq!(names(&a), ["alpha", "beta"]);
}
