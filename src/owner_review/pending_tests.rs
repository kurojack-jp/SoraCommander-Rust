use std::sync::Barrier;

use super::*;
use crate::owner_review::tests::command;

#[test]
fn activity_snapshot_observes_recent_and_active_windows_without_pruning() {
    let store = PendingReviews::default();
    let now = Instant::now();
    let first = store.create_at(command(1, &[], 1.0, 128), now).unwrap();
    let second = store.create_at(command(2, &[], 1.0, 128), now).unwrap();
    store.reject(second.pending_id()).unwrap();
    let at_admission = store.activity_snapshot_with(|| now).unwrap();
    let row = |review: &PendingReview, active| (review.command().request_id().to_owned(), review.pending_id().to_owned(), active);
    assert_eq!(at_admission, [row(&first, true), row(&second, false)]);
    assert_eq!(store.activity_snapshot_with(|| now + Duration::from_secs(60)).unwrap(), [row(&first, false), row(&second, false)]);
    assert!(store.activity_snapshot_with(|| now + Duration::from_secs(600)).unwrap().is_empty());
    assert_eq!(store.activity_snapshot_with(|| now).unwrap(), at_admission);
}

#[test]
fn pending_capacity_exact_values_and_one_use() {
    let store = PendingReviews::default();
    let now = Instant::now();
    let first = store.create_at(command(0, &[], 1.0, 128), now).expect("first review");
    assert!(lower_hex_id(first.pending_id(), 32));
    assert_eq!(first.expires_at(), now + Duration::from_secs(288));
    for index in 1..128 {
        store.create_at(command(index, &[], 1.0, 128), now).unwrap_or_else(|error| panic!("capacity {index}: {error:?}"));
    }
    assert_eq!(store.pending_at(now).unwrap().len(), 128);
    assert_eq!(store.create_at(command(128, &[], 1.0, 128), now).err(), Some(PendingError::Capacity));
    for different in [command(0, &[], 2.0, 128), command(0, &[], 1.0, 129), command(0, &[""], 1.0, 128)] {
        assert_eq!(store.create_at(different, now).err(), Some(PendingError::Conflict));
    }
    assert_eq!(store.create_at(command(0, &[], 1.0, 128), now).ok().unwrap().pending_id(), first.pending_id());
    assert!(matches!(store.consume(&first, now), Consume::Unavailable));
    assert!(matches!(store.claim(first.pending_id(), now), Claim::Live(_)));
    assert!(matches!(store.consume(&first, now), Consume::Live(_)));
    assert!(matches!(store.consume(&first, now), Consume::Unavailable));
    assert_eq!(store.pending_at(now).unwrap().len(), 127);
    assert!(store.create_at(command(128, &[], 1.0, 128), now).is_ok());
    assert_eq!(store.create_at(command(0, &[], 1.0, 128), now).ok().unwrap().pending_id(), first.pending_id());
    assert_eq!(store.pending_at(now + Duration::from_secs(60)).unwrap().len(), 0);
}

#[test]
fn recent_expiry_oldest_eviction_and_live_id_precedence() {
    let store = PendingReviews::default();
    let now = Instant::now();
    let live = store.create_at(command(0, &[], 1.0, 128), now).ok().unwrap();
    let mut retired = Vec::new();
    for index in 1..=1024 {
        let review = store.create_at(command(index, &[], 1.0, 128), now).ok().unwrap();
        store.reject(review.pending_id()).unwrap();
        retired.push(review);
    }
    assert_eq!(store.0.lock().unwrap().recent.len(), 1024);
    assert_eq!(store.create_at(command(0, &[], 1.0, 128), now).ok().unwrap().pending_id(), live.pending_id());
    assert_eq!(store.create_at(command(0, &["changed"], 1.0, 128), now).err(), Some(PendingError::Conflict));
    assert_eq!(store.create_at(command(1, &[], 1.0, 128), now).ok().unwrap().pending_id(), retired[0].pending_id());
    let next = store.create_at(command(1025, &[], 1.0, 128), now).ok().unwrap();
    store.reject(next.pending_id()).unwrap();
    let replaced = store.create_at(command(1, &[], 1.0, 128), now).ok().unwrap();
    assert_ne!(replaced.pending_id(), retired[0].pending_id());
    let last = retired.last().unwrap();
    let just_before = now + Duration::from_secs(600) - Duration::from_millis(1);
    assert_eq!(store.create_at(command(1024, &[], 1.0, 128), just_before).ok().unwrap().pending_id(), last.pending_id());
    assert_eq!(store.create_at(command(1024, &["changed"], 1.0, 128), just_before).err(), Some(PendingError::Conflict));
    assert_ne!(store.create_at(command(1024, &[], 1.0, 128), now + Duration::from_secs(600)).ok().unwrap().pending_id(), last.pending_id());
}

#[test]
fn pending_id_collision_and_expiry_at_consume_fail_closed() {
    let store = PendingReviews::default();
    let now = Instant::now();
    let collision = || Ok("0123456789abcdef0123456789abcdef".to_owned());
    let first = store.create_with_id(command(1, &[], 1.0, 128), now, collision).ok().unwrap();
    assert_eq!(store.create_with_id(command(2, &[], 1.0, 128), now, collision).err(), Some(PendingError::IdUnavailable));
    assert!(matches!(store.claim(first.pending_id(), now), Claim::Live(_)));
    assert!(matches!(store.consume(&first, now + Duration::from_secs(228)), Consume::Expired));
    assert!(matches!(store.consume(&first, first.expires_at()), Consume::Unavailable));
    assert_eq!(store.create_with_id(command(2, &[], 1.0, 128), first.expires_at(), collision).err(), Some(PendingError::IdUnavailable));
    assert!(matches!(store.claim(first.pending_id(), first.expires_at()), Claim::Missing));
}

#[test]
fn late_claim_keeps_full_review_and_grace_but_unclaimed_admission_still_expires() {
    let store = PendingReviews::default();
    let offered = Instant::now();
    let claim_at = offered + Duration::from_secs(59);
    let first = store.create_at(command(1, &[], 1.0, 128), offered).unwrap();
    let unclaimed = store.create_at(command(2, &[], 1.0, 128), offered).unwrap();
    assert!(matches!(store.claim(first.pending_id(), claim_at), Claim::Live(_)));
    assert!(matches!(store.claim(unclaimed.pending_id(), offered + Duration::from_secs(60)), Claim::Missing));
    let last_review_instant = claim_at + Duration::from_secs(225) - Duration::from_nanos(1);
    assert_eq!(store.pending_at(last_review_instant).unwrap()[0].pending_id(), first.pending_id());
    assert!(matches!(store.claim(first.pending_id(), last_review_instant), Claim::AlreadyClaimed));
    assert!(matches!(store.consume(&first, last_review_instant), Consume::Live(_)));
    assert!(matches!(store.consume(&first, last_review_instant), Consume::Unavailable));

    let second = store.create_at(command(3, &[], 1.0, 128), offered).unwrap();
    assert!(matches!(store.claim(second.pending_id(), claim_at), Claim::Live(_)));
    assert!(matches!(store.consume(&second, claim_at + Duration::from_secs(228)), Consume::Expired));
}

#[test]
fn a_removed_claim_never_retires_or_consumes_a_reissued_id() {
    let store = PendingReviews::default();
    let now = Instant::now();
    let reused_id = || Ok("fedcba9876543210fedcba9876543210".to_owned());
    let old = store.create_with_id(command(0, &["old"], 1.0, 128), now, reused_id).ok().unwrap();
    assert!(matches!(store.claim(old.pending_id(), now), Claim::Live(_)));
    store.reject(old.pending_id()).unwrap();
    for seq in 1..=1024 {
        let entry = store.create_with_id(command(seq, &[], 1.0, 128), now, || Ok(format!("{seq:032x}"))).ok().unwrap();
        store.reject(entry.pending_id()).unwrap();
    }
    let replacement = store.create_with_id(command(0, &["replacement"], 1.0, 128), now, reused_id).ok().unwrap();
    assert_eq!(replacement.pending_id(), old.pending_id());
    assert!(matches!(store.claim(replacement.pending_id(), now), Claim::Live(_)));
    assert!(!store.has_claim(&old));
    assert_eq!(store.reject_claim(&old), Err(PendingError::Unavailable));
    assert!(matches!(store.consume(&old, now), Consume::Unavailable));
    assert!(store.has_claim(&replacement));
    let Consume::Live(record) = store.consume(&replacement, now) else { panic!("replacement remains consumable") };
    assert_eq!(record.command().argv(), ["replacement"]);
}

#[test]
fn concurrent_dialog_claim_has_only_one_winner() {
    let store = PendingReviews::default();
    let now = Instant::now();
    let review = store.create_at(command(1, &[], 1.0, 128), now).ok().unwrap();
    let contenders = Barrier::new(2);
    let count = std::thread::scope(|scope| {
        let attempt = || {
            contenders.wait();
            match store.claim(review.pending_id(), now) {
                Claim::Live(_) => 1,
                Claim::AlreadyClaimed => 0,
                _ => panic!("unexpected claim result"),
            }
        };
        let first = scope.spawn(attempt);
        let second = attempt();
        first.join().unwrap() + second
    });
    assert_eq!(count, 1);
    store.reject(review.pending_id()).unwrap();
    assert!(matches!(store.claim(review.pending_id(), now), Claim::Missing));
}
