use super::*;
use amazon_s3_drive_lib::{models::GlobalSyncState, sync_engine::config_fingerprint};
use std::time::Duration;
use tokio::time::{sleep, timeout};

const KEY: &str = "documents/test.txt";

fn download(f: &Fixture) -> SyncOperation {
    SyncOperation {
        operation_type: SyncOperationType::Download,
        s3_key: KEY.into(),
        local_path: f.local().to_string_lossy().into_owned(),
        extra: None,
    }
}

async fn until(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sync did not reach the expected state");
}

#[tokio::test]
async fn interrupted_download_keeps_the_local_edit_when_reopening_sqlite() {
    let f = Fixture::new();
    f.synced();
    f.db.set_config_fingerprint(&config_fingerprint(&f.config))
        .unwrap();
    f.remote_write(b"remote update");
    {
        let queue = f.engine().queue_manager();
        queue.enqueue(download(&f)).unwrap();
        queue.dequeue_next().unwrap().unwrap();
    }
    fs::write(f.local(), b"local edit while stopped").unwrap();
    let engine = f.engine();
    engine.start().await.unwrap();
    engine.stop().await.unwrap();
    assert_eq!(fs::read(f.local()).unwrap(), b"local edit while stopped");
    assert_eq!(
        f.remote.lock().unwrap().objects[KEY].bytes,
        b"remote update"
    );
    assert!(engine.health().needs_review);
    assert_eq!(engine.queue_manager().count_pending().unwrap(), 0);
}

#[tokio::test]
async fn corrupted_download_retries_as_download_even_if_destination_exists() {
    for retry_all in [false, true] {
        let f = Fixture::new();
        f.synced();
        f.remote_write(b"remote update");
        f.remote.lock().unwrap().corrupt_downloads = true;
        let engine = f.engine();
        engine.queue_manager().enqueue(download(&f)).unwrap();
        engine.process_queue().await.unwrap();
        assert_eq!(engine.health().state, GlobalSyncState::Error);
        assert_eq!(fs::read(f.local()).unwrap(), b"original");
        assert_eq!(fs::read_dir(&f.config.local_path).unwrap().count(), 1);
        f.remote.lock().unwrap().corrupt_downloads = false;
        if retry_all {
            assert_eq!(engine.retry_all_failed().await.unwrap(), 1);
        } else {
            engine.retry_file(KEY).await.unwrap();
        }
        assert_eq!(fs::read(f.local()).unwrap(), b"remote update");
        assert_eq!(
            f.remote.lock().unwrap().objects[KEY].bytes,
            b"remote update"
        );
        assert!(!engine
            .queue_manager()
            .has_unfinished_operation(KEY)
            .unwrap());
        assert!(!engine.health().needs_review);
    }
}

#[tokio::test]
async fn retry_all_recovers_failed_rows_without_in_memory_status() {
    let f = Fixture::new();
    f.remote_write(b"download after restart");
    let queue = f.engine().queue_manager();
    queue.enqueue(download(&f)).unwrap();
    let item = queue.dequeue_next().unwrap().unwrap();
    queue.mark_failed(item.id, "interrupted").unwrap();
    drop(queue);
    let restarted = f.engine();
    assert!(restarted.health().has_failed_operations);
    assert_eq!(restarted.retry_all_failed().await.unwrap(), 1);
    assert!(!restarted.health().has_failed_operations);
    assert_eq!(fs::read(f.local()).unwrap(), b"download after restart");
    assert_eq!(restarted.retry_all_failed().await.unwrap(), 0);
}

#[tokio::test]
async fn reconnect_drains_offline_edits_across_repeated_worker_restarts() {
    let f = Fixture::new();
    let network = NetworkDetector::new();
    let engine = f.engine_with_network(network.clone());
    for cycle in 0..3 {
        engine.start().await.unwrap();
        network.set_online(false);
        let bytes = format!("version {cycle}");
        fs::write(f.local(), &bytes).unwrap();
        engine
            .process_local_event(LocalFsEvent::Modified(f.local()))
            .await
            .unwrap();
        engine.process_queue().await.unwrap();
        assert_eq!(engine.health().state, GlobalSyncState::Offline);
        assert!(engine.queue_manager().count_pending().unwrap() > 0);
        network.set_online(true);
        until(|| {
            f.remote
                .lock()
                .unwrap()
                .objects
                .get(KEY)
                .is_some_and(|o| o.bytes == bytes.as_bytes())
                && engine.health().state == GlobalSyncState::UpToDate
        })
        .await;
        timeout(Duration::from_secs(5), engine.stop())
            .await
            .unwrap()
            .unwrap();
        assert!(!engine.is_running());
        assert_eq!(engine.queue_manager().count_pending().unwrap(), 0);
    }
}

#[tokio::test]
async fn editing_during_download_keeps_both_versions() {
    let mut f = Fixture::new();
    f.synced();
    f.remote_write(&vec![42; 512]);
    f.client = f.client.with_bandwidth_limit(1);
    let engine = f.engine();
    engine.queue_manager().enqueue(download(&f)).unwrap();
    let worker = Arc::clone(&engine);
    let transfer = tokio::spawn(async move { worker.process_queue().await });
    until(|| fs::read_dir(&f.config.local_path).unwrap().count() > 1).await;
    fs::write(f.local(), b"edited during download").unwrap();
    transfer.await.unwrap().unwrap();
    assert!(fs::read(f.local()).unwrap() == b"edited during download");
    assert!(engine.health().needs_review);
    assert_eq!(f.remote.lock().unwrap().objects[KEY].bytes, vec![42; 512]);
}

#[tokio::test]
async fn deletion_during_download_requires_review_instead_of_recreating_the_file() {
    let mut f = Fixture::new();
    f.synced();
    f.remote_write(&vec![7; 512]);
    f.client = f.client.with_bandwidth_limit(1);
    let engine = f.engine();
    engine.queue_manager().enqueue(download(&f)).unwrap();
    let worker = Arc::clone(&engine);
    let transfer = tokio::spawn(async move { worker.process_queue().await });
    until(|| fs::read_dir(&f.config.local_path).unwrap().count() > 1).await;
    fs::remove_file(f.local()).unwrap();
    transfer.await.unwrap().unwrap();
    assert!(!f.local().exists());
    let reviews = engine.deletion_reviews().unwrap();
    assert_eq!(reviews.len(), 1);
    assert!(reviews[0].other_side_changed);
    assert_eq!(reviews[0].deleted_side, "local");
    assert_eq!(fs::read_dir(&f.config.local_path).unwrap().count(), 0);
}

#[tokio::test]
async fn one_failed_operation_does_not_block_nested_downloads_or_get_retried_by_another_key() {
    let f = Fixture::new();
    f.remote_write(b"nested");
    let nested = "documents/sub/folder/report.txt";
    let object = f.remote.lock().unwrap().objects.remove(KEY).unwrap();
    f.remote
        .lock()
        .unwrap()
        .objects
        .insert(nested.into(), object);
    let engine = f.engine();
    let queue = engine.queue_manager();
    queue.enqueue(download(&f)).unwrap();
    let path = f.local().with_file_name("sub").join("folder/report.txt");
    queue
        .enqueue(SyncOperation {
            s3_key: nested.into(),
            local_path: path.to_string_lossy().into_owned(),
            ..download(&f)
        })
        .unwrap();
    engine.process_queue().await.unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"nested");
    assert!(queue.has_unfinished_operation(KEY).unwrap());
    assert!(!queue.has_unfinished_operation(nested).unwrap());
    f.remote_write(b"available again");
    engine.retry_file(KEY).await.unwrap();
    assert_eq!(fs::read(f.local()).unwrap(), b"available again");
    assert!(!queue.has_unfinished_operation(KEY).unwrap());
}

#[tokio::test]
async fn stop_waits_for_a_real_transfer_and_preserves_the_remaining_queue() {
    let mut f = Fixture::new();
    f.config.max_concurrent_transfers = 1;
    f.client = f.client.with_bandwidth_limit(1);
    f.db.set_config_fingerprint(&config_fingerprint(&f.config))
        .unwrap();
    let engine = f.engine();
    fs::write(f.local(), vec![9; 512]).unwrap();
    let second = f.local().with_file_name("second.txt");
    fs::write(&second, b"second").unwrap();
    for path in [f.local(), second] {
        engine
            .process_local_event(LocalFsEvent::Created(path))
            .await
            .unwrap();
    }
    let worker = Arc::clone(&engine);
    let transfer = tokio::spawn(async move { worker.process_queue().await });
    until(|| {
        engine
            .active_transfers_count()
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    timeout(Duration::from_secs(5), engine.stop())
        .await
        .unwrap()
        .unwrap();
    transfer.await.unwrap().unwrap();
    assert_eq!(f.remote.lock().unwrap().objects[KEY].bytes.len(), 512);
    assert_eq!(engine.queue_manager().count_pending().unwrap(), 1);
    let restarted = f.engine();
    restarted.start().await.unwrap();
    restarted.stop().await.unwrap();
    assert_eq!(
        f.remote.lock().unwrap().objects["documents/second.txt"].bytes,
        b"second"
    );
    assert_eq!(restarted.queue_manager().count_pending().unwrap(), 0);
}
