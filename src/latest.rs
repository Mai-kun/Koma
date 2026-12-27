//! Coalesce requests from a single UI producer. Start one worker lazily,
//! and release it when its owner goes away.
use std::cell::OnceCell;

pub(super) fn latest_worker<T: Send + 'static>(
    name: &'static str,
    work: impl Fn(T) + Clone + Send + 'static,
) -> impl Fn(T) {
    let queue = OnceCell::new();
    move |request| {
        let (send, pending) = queue.get_or_init(|| {
            let (send, jobs) = crossbeam_channel::bounded(1);
            let pending = jobs.clone();
            let work = work.clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    for job in jobs {
                        work(job);
                    }
                })
                .expect("start background worker");
            (send, pending)
        });
        // Only the consumer can race with us, and it can only free space.
        let _ = pending.try_recv();
        send.try_send(request).expect("single producer");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_running_and_latest_requests_survive() {
        let (events, seen) = crossbeam_channel::unbounded();
        let (release, gate) = crossbeam_channel::bounded(1);
        let submit = latest_worker("test", move |n| {
            events.send(n).unwrap();
            if n == 1 {
                gate.recv().unwrap();
            }
        });
        submit(1);
        assert_eq!(seen.recv().unwrap(), 1);
        for n in 2..=100 {
            submit(n);
        }
        drop(submit);
        release.send(()).unwrap();
        assert_eq!(seen.iter().collect::<Vec<_>>(), [100]);
    }
}
