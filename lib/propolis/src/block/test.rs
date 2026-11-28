// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io::{Error, ErrorKind, Result};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, BarrierWaitResult};

use anyhow::Context;

use crate::block;
use crate::tasks::ThreadGroup;
use crate::vmm::MemCtx;

/// Block size used for [TestBackend]. Use a small value to make it easier to
/// test operations.
pub const TEST_BACKEND_BLOCK_SIZE: u32 = 1;

const TEST_BACKEND_LEN: u8 = 64;

/// Block device backend that allows controlling the flow of operations.
///
/// When blocking is enabled, requests are held pending until [Self::dma_wait]
/// and [Self::dma_release] are called.
///
/// Performs a DMA to guest memory using the DMA offset as the value written to
/// memory.
pub struct TestBackend {
    shared_state: Arc<SharedState>,
    block_attach: block::BackendAttachment,
    workers: ThreadGroup,
}
impl TestBackend {
    pub fn create() -> Arc<Self> {
        // Serialize operations to help tests be more deterministic. Request
        // blocking also uses a barrier, so multiple concurrent operations
        // could unblock each other.
        let worker_count = NonZeroUsize::new(1).unwrap();
        let info = block::DeviceInfo {
            block_size: TEST_BACKEND_BLOCK_SIZE,
            total_size: TEST_BACKEND_LEN as u64,
            read_only: false,
            supports_discard: false,
        };
        let block_attach = block::BackendAttachment::new(worker_count, info);

        Arc::new(Self {
            shared_state: Arc::new(SharedState {
                block: false.into(),
                started: Barrier::new(2),
                release: Barrier::new(2),
                data: core::array::from_fn(|i| i as u8),
            }),
            block_attach,

            workers: ThreadGroup::new(),
        })
    }

    /// Enable or disable operation blocking.
    pub fn block(&self, block: bool) {
        self.shared_state.block.store(block, Ordering::Relaxed);
    }

    /// Blocks until a DMA request is ready to proceed.
    pub fn dma_wait(&self) -> BarrierWaitResult {
        self.shared_state.started.wait()
    }

    /// Releases a pending DMA request.
    pub fn dma_release(&self) -> BarrierWaitResult {
        self.shared_state.release.wait()
    }

    fn spawn_workers(&self) -> Result<()> {
        let count = self.block_attach.max_workers().get();
        let spawn_results = (0..count).map(|n| {
            let shared_state = self.shared_state.clone();
            let wctx = self.block_attach.worker(n);
            std::thread::Builder::new()
                .name(format!("test-backend worker {n}"))
                .spawn(move || {
                    let wctx = wctx
                        .activate_sync()
                        .expect("worker slot is uncontended");
                    shared_state.processing_loop(wctx);
                })
        });

        self.workers.extend(spawn_results.into_iter())
    }
}
#[async_trait::async_trait]
impl block::Backend for TestBackend {
    fn attachment(&self) -> &block::BackendAttachment {
        &self.block_attach
    }

    async fn start(&self) -> anyhow::Result<()> {
        self.block_attach.start();
        if let Err(e) = self.spawn_workers() {
            self.block_attach.stop();
            self.workers.block_until_joined();
            Err(e).context("failure while spawning workers")
        } else {
            Ok(())
        }
    }

    async fn stop(&self) -> () {
        self.block_attach.stop();
        self.workers.block_until_joined();
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct SharedState {
    block: AtomicBool,
    started: Barrier,
    release: Barrier,
    data: [u8; TEST_BACKEND_LEN as usize],
}
impl SharedState {
    fn processing_loop(&self, wctx: block::SyncWorkerCtx) {
        while let Some(dreq) = wctx.block_for_req() {
            let req = dreq.req();
            if req.op.is_discard() || req.op.is_write() {
                dreq.complete(block::Result::Unsupported);
                continue;
            }

            if self.block.load(Ordering::Relaxed) {
                self.started.wait();
                self.release.wait();
            }

            let res = match wctx
                .acc_mem()
                .access()
                .and_then(|mem| self.process_request(&req, &mem).ok())
            {
                Some(_) => block::Result::Success,
                None => block::Result::Failure,
            };

            dreq.complete(res);
        }
    }

    fn process_request(
        &self,
        req: &block::Request,
        mem: &MemCtx,
    ) -> Result<()> {
        match req.op {
            block::Operation::Read(off, len) => {
                let maps = req.mappings(mem).ok_or_else(|| {
                    Error::new(ErrorKind::Other, "bad guest region")
                })?;
                super::in_memory::process_read_request(
                    &self.data, off as u64, len, &maps,
                )?;
            }
            block::Operation::Write(_, _) | block::Operation::Discard(..) => {
                unreachable!("handled in processing_loop()");
            }
            block::Operation::Flush => {
                // nothing to do
            }
        }

        Ok(())
    }
}
