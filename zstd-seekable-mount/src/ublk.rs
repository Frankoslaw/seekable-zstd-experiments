use std::{
    rc::Rc,
    sync::{Arc, Mutex, mpsc},
    thread,
};

use anyhow::{Context, ensure};
use libublk::{
    BufDesc, UblkError, UblkFlags,
    ctrl::{UblkCtrl, UblkCtrlBuilder},
    helpers::IoBuf,
    io::{UblkDev, UblkQueue},
    sys,
};

use crate::{
    block::{BlockDevice, seekable::ZstdSeekableBackend},
    partitions::{AutoMount, MountSet},
};

const SECTOR_SIZE: u64 = 512;

pub fn serve(
    backend: Arc<ZstdSeekableBackend>,
    auto_mount: Option<AutoMount>,
) -> anyhow::Result<()> {
    let size = backend.len();
    ensure!(
        size > 0 && size.is_multiple_of(SECTOR_SIZE),
        "ublk requires a nonempty image whose size is a multiple of 512 bytes"
    );

    let ctrl = Arc::new(
        UblkCtrlBuilder::default()
            .name("zstd-seekable")
            .nr_queues(1)
            .dev_flags(UblkFlags::UBLK_DEV_F_ADD_DEV)
            .build()
            .map_err(device_creation_error)?,
    );
    let mounts: Arc<Mutex<Option<MountSet>>> = Arc::new(Mutex::new(None));
    let signal_mounts = Arc::clone(&mounts);
    let (signal_tx, signal_rx) = mpsc::channel();
    let startup_shutdown = signal_tx.clone();
    ctrlc::set_handler(move || {
        let _ = signal_tx.send(());
    })?;
    let device_id = ctrl.dev_info().dev_id as i32;
    thread::spawn(move || {
        while signal_rx.recv().is_ok() {
            log::info!("Cleaning up mounts and stopping ublk device");
            let mut mounted = signal_mounts.lock().unwrap();
            if let Some(set) = mounted.as_mut()
                && let Err(error) = set.unmount_all()
            {
                log::error!("Failed to unmount partitions: {error}");
                continue;
            }
            mounted.take();
            drop(mounted);
            match UblkCtrl::new_simple(device_id).and_then(|ctrl| ctrl.kill_dev()) {
                Ok(_) => break,
                Err(error) => log::error!("Failed to stop ublk device: {error}"),
            }
        }
    });

    let device_mounts = Arc::clone(&mounts);
    let startup_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let device_error = Arc::clone(&startup_error);
    let result = ctrl.run_target(
        |dev| {
            dev.set_default_params(size);
            dev.tgt.params.basic.attrs = sys::UBLK_ATTR_READ_ONLY;
            Ok(())
        },
        move |qid, dev| {
            if let Err(error) = serve_queue(qid, dev, Arc::clone(&backend)) {
                log::error!("ublk queue {qid} stopped: {error}");
            }
        },
        move |ctrl| {
            let source = std::path::PathBuf::from(format!("/dev/ublkb{}", ctrl.dev_info().dev_id));
            log::info!("Read-only block device ready: {}", source.display());
            if let Some(options) = auto_mount {
                let mut mounted = device_mounts.lock().unwrap();
                match MountSet::mount(&source, &options) {
                    Ok(set) => {
                        *mounted = Some(set);
                        log::info!("Press Ctrl+C to unmount and remove the device");
                    }
                    Err(error) => {
                        log::error!("Automatic mount failed: {error:#}");
                        *device_error.lock().unwrap() = Some(error);
                        drop(mounted);
                        if startup_shutdown.send(()).is_err() {
                            log::error!("Could not request ublk shutdown after mount failure");
                        }
                    }
                }
            } else {
                log::info!("Press Ctrl+C to remove the device");
            }
        },
    );
    let cleanup = if let Some(mut set) = mounts.lock().unwrap().take() {
        set.unmount_all()
    } else {
        Ok(())
    };
    let _ = ctrl.del_dev();
    if let Some(error) = startup_error.lock().unwrap().take() {
        return Err(error);
    }
    cleanup?;
    result.context("ublk device stopped with an error")?;
    Ok(())
}

fn device_creation_error(error: UblkError) -> anyhow::Error {
    match error {
        UblkError::UringIOError(status) if status < 0 => {
            let cause = std::io::Error::from_raw_os_error(-status);
            anyhow::anyhow!("Could not create ublk device: {cause} (kernel status {status})")
        }
        other => anyhow::Error::new(other).context("Could not create ublk device"),
    }
}

fn serve_queue(qid: u16, dev: &UblkDev, backend: Arc<ZstdSeekableBackend>) -> anyhow::Result<()> {
    let queue = Rc::new(UblkQueue::new(qid, dev)?);
    let executor = Rc::new(smol::LocalExecutor::new());
    let tasks: Vec<_> = (0..dev.dev_info.queue_depth)
        .map(|tag| {
            let queue = Rc::clone(&queue);
            let backend = Arc::clone(&backend);
            executor.spawn(async move { io_task(&queue, tag, &backend).await })
        })
        .collect();

    smol::block_on(executor.run(async {
        let run_tasks = || while executor.try_tick() {};
        let done = || tasks.iter().all(|task| task.is_finished());
        libublk::wait_and_handle_io_events(&queue, Some(20), run_tasks, done).await
    }))?;
    Ok(())
}

async fn io_task(
    queue: &UblkQueue<'_>,
    tag: u16,
    backend: &ZstdSeekableBackend,
) -> Result<(), UblkError> {
    let mut buffer = IoBuf::<u8>::new(queue.dev.dev_info.max_io_buf_bytes as usize);
    queue
        .submit_io_prep_cmd(tag, BufDesc::Slice(buffer.as_slice()), 0, Some(&buffer))
        .await?;
    loop {
        let result = handle_request(queue, tag, buffer.as_mut_slice(), backend);
        queue
            .submit_io_commit_cmd(tag, BufDesc::Slice(buffer.as_slice()), result)
            .await?;
    }
}

fn handle_request(
    queue: &UblkQueue<'_>,
    tag: u16,
    buffer: &mut [u8],
    backend: &impl BlockDevice,
) -> i32 {
    let request = queue.get_iod(tag);
    process_request(
        request.op_flags & 0xff,
        request.start_sector,
        request.nr_sectors,
        buffer,
        backend,
    )
}

fn process_request(
    op: u32,
    start_sector: u64,
    nr_sectors: u32,
    buffer: &mut [u8],
    backend: &impl BlockDevice,
) -> i32 {
    match op {
        sys::UBLK_IO_OP_READ => {
            let Some(offset) = start_sector.checked_mul(SECTOR_SIZE) else {
                return -libc::EINVAL;
            };
            let Some(bytes) = (nr_sectors as u64).checked_mul(SECTOR_SIZE) else {
                return -libc::EINVAL;
            };
            let Ok(bytes) = usize::try_from(bytes) else {
                return -libc::EINVAL;
            };
            read_sectors(backend, offset, buffer, bytes)
        }
        sys::UBLK_IO_OP_FLUSH => 0,
        sys::UBLK_IO_OP_WRITE => -libc::EROFS,
        _ => -libc::EOPNOTSUPP,
    }
}

fn read_sectors(backend: &impl BlockDevice, offset: u64, buffer: &mut [u8], bytes: usize) -> i32 {
    if bytes > buffer.len() || bytes > i32::MAX as usize {
        return -libc::EINVAL;
    }
    match backend.read_at(offset, &mut buffer[..bytes]) {
        Ok(read) if read == bytes => bytes as i32,
        Ok(_) | Err(_) => -libc::EIO,
    }
}

#[cfg(test)]
mod tests {
    use super::{process_request, read_sectors};
    use crate::block::BlockDevice;
    use std::io;

    struct Data(Vec<u8>);

    impl BlockDevice for Data {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.0.get(offset as usize..).unwrap_or_default();
            let count = data.len().min(buf.len());
            buf[..count].copy_from_slice(&data[..count]);
            Ok(count)
        }
    }

    #[test]
    fn reads_full_request_and_rejects_short_reads() {
        let data = Data(vec![7; 512]);
        let mut buffer = [0; 512];
        assert_eq!(read_sectors(&data, 0, &mut buffer, 512), 512);
        assert_eq!(buffer, [7; 512]);
        assert_eq!(read_sectors(&data, 512, &mut buffer, 512), -libc::EIO);
        assert_eq!(
            process_request(libublk::sys::UBLK_IO_OP_WRITE, 0, 1, &mut buffer, &data),
            -libc::EROFS
        );
        assert_eq!(
            process_request(libublk::sys::UBLK_IO_OP_FLUSH, 0, 0, &mut buffer, &data),
            0
        );
    }
}
