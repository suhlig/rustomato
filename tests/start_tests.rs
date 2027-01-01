mod start_tests {
    use chrono::{Local, TimeZone};
    use rustomato::persistence::Repository;
    use rustomato::scheduling::{Scheduler, auto_break_minutes};
    use rustomato::{Kind, Schedulable};
    use std::path::PathBuf;

    fn scheduler() -> Scheduler {
        Scheduler::new(
            Repository::new("file::memory:"),
            PathBuf::from("."),
            false,
            true,
        )
    }

    fn local_ts(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
        Local
            .with_ymd_and_hms(y, m, d, h, min, 0)
            .unwrap()
            .timestamp()
    }

    fn seed_finished(
        repo: &Repository,
        kind: Kind,
        duration: i64,
        started_at: i64,
        finished_at: i64,
    ) {
        let mut s = Schedulable::new(0, kind, duration);
        s.started_at = started_at;
        s.finished_at = finished_at;
        repo.save_external_finished(&s).expect("seeding entry");
    }

    #[test]
    fn auto_break_minutes_short_and_long() {
        assert_eq!(auto_break_minutes(0), 5);
        assert_eq!(auto_break_minutes(3), 5);
        assert_eq!(auto_break_minutes(4), 15);
        assert_eq!(auto_break_minutes(8), 15);
    }

    #[test]
    fn next_kind_with_no_entries_is_pomodoro() {
        let now = local_ts(2026, 5, 29, 14, 0);
        assert_eq!(scheduler().next_kind_at(now).unwrap(), Kind::Pomodoro);
    }

    #[test]
    fn next_kind_after_recent_finished_pomodoro_is_break() {
        let now = local_ts(2026, 5, 29, 14, 0);
        let scheduler = scheduler();
        seed_finished(
            scheduler.repo(),
            Kind::Pomodoro,
            25,
            now - 25 * 60 - 60,
            now - 60,
        );
        assert_eq!(scheduler.next_kind_at(now).unwrap(), Kind::Break);
    }

    #[test]
    fn next_kind_after_old_finished_pomodoro_is_pomodoro() {
        let now = local_ts(2026, 5, 29, 14, 0);
        let scheduler = scheduler();
        seed_finished(
            scheduler.repo(),
            Kind::Pomodoro,
            25,
            now - 25 * 60 - 600,
            now - 600,
        );
        assert_eq!(scheduler.next_kind_at(now).unwrap(), Kind::Pomodoro);
    }

    #[test]
    fn next_kind_uses_long_break_after_four_pomodoros() {
        let now = local_ts(2026, 5, 29, 14, 0);
        let scheduler = scheduler();
        for minutes_ago in [10, 40, 70, 100] {
            let finished_at = now - minutes_ago * 60;
            seed_finished(
                scheduler.repo(),
                Kind::Pomodoro,
                25,
                finished_at - 25 * 60,
                finished_at,
            );
        }
        // 10 minutes ago is within the 15-minute long break …
        assert_eq!(scheduler.next_kind_at(now).unwrap(), Kind::Break);
        // … but 20 minutes ago is not.
        let later = now + 10 * 60;
        assert_eq!(scheduler.next_kind_at(later).unwrap(), Kind::Pomodoro);
    }

    #[test]
    fn next_kind_after_recent_cancelled_pomodoro_is_pomodoro() {
        let now = local_ts(2026, 5, 29, 14, 0);
        let scheduler = scheduler();
        let mut pom = Schedulable::new(std::process::id(), Kind::Pomodoro, 25);
        pom.started_at = now - 60;
        let mut pom = scheduler.repo().save(&pom).expect("saving active");
        pom.cancelled_at = now;
        scheduler.repo().save(&pom).expect("cancelling");
        assert_eq!(scheduler.next_kind_at(now).unwrap(), Kind::Pomodoro);
    }

    #[test]
    fn next_kind_after_recent_finished_break_is_pomodoro() {
        let now = local_ts(2026, 5, 29, 14, 0);
        let scheduler = scheduler();
        seed_finished(
            scheduler.repo(),
            Kind::Break,
            5,
            now - 5 * 60 - 60,
            now - 60,
        );
        assert_eq!(scheduler.next_kind_at(now).unwrap(), Kind::Pomodoro);
    }
}
