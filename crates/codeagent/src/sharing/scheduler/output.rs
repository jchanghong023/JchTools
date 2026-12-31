//! CS-06/07：只交付可见流块或成功尝试的聚合输入。交付后不再回放。
use super::{ClientResponse, Clock, Fault, Input, Uuid, Value};

const BUFFER_BYTES: usize = 32 * 1024 * 1024;
const BUFFER_CHUNKS: usize = 32 * 1024;

pub(super) struct Output<'a> {
    response: ClientResponse<'a>,
    request: Option<Uuid>,
    emit: &'a mut dyn FnMut(Value) -> bool,
    handed_off: bool,
    chunks: Vec<Value>,
    bytes: usize,
}

impl<'a> Output<'a> {
    pub(super) fn new(
        response: ClientResponse<'a>,
        request: Option<Uuid>,
        emit: &'a mut dyn FnMut(Value) -> bool,
    ) -> Self {
        Self {
            response,
            request,
            emit,
            handed_off: false,
            chunks: Vec::new(),
            bytes: 0,
        }
    }

    pub(super) fn handed_off(&self) -> bool {
        self.handed_off
    }

    pub(super) fn push(&mut self, chunk: Value) -> Result<(), Fault> {
        if self.response.streaming() {
            if let Some(value) = self.response.stream_chunk(chunk, self.request)? {
                // 回调可能写完响应头才失败。实际字节是否写出由客户端连接独立判断。
                self.handed_off = true;
                if !(self.emit)(value) {
                    return Err(Fault::Cancelled);
                }
            }
            return Ok(());
        }
        if self.chunks.len() >= BUFFER_CHUNKS {
            return Err(Fault::Broken);
        }
        let mut budget = Budget(BUFFER_BYTES - self.bytes);
        serde_json::to_writer(&mut budget, &chunk).map_err(|_| Fault::Broken)?;
        self.bytes = BUFFER_BYTES - budget.0;
        self.chunks.push(chunk);
        Ok(())
    }

    pub(super) fn prepare_replay(&mut self) -> bool {
        if self.handed_off {
            return false;
        }
        self.chunks.clear();
        self.bytes = 0;
        true
    }

    pub(super) fn flush(&mut self, input: &Input<'_>, clock: &dyn Clock) -> Result<(), Fault> {
        for chunk in self.chunks.drain(..) {
            input.check(clock.now())?;
            if !(self.emit)(chunk) {
                return Err(Fault::Cancelled);
            }
        }
        input.check(clock.now())
    }
}

struct Budget(usize);
impl std::io::Write for Budget {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(data.len())
            .ok_or(std::io::ErrorKind::OutOfMemory)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
