//! CS-06/07：只交付可见流块或成功尝试的聚合输入。交付后不再回放。
use super::{ClientResponse, Clock, Fault, Input, Uuid, Value};
use crate::sharing::gateway::Aggregator;

const BUFFER_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct Output<'a> {
    response: ClientResponse<'a>,
    request: Option<Uuid>,
    emit: &'a mut dyn FnMut(Value) -> bool,
    handed_off: bool,
    aggregate: Option<Aggregator>,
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
            aggregate: Some(Aggregator::default()),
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
        let mut budget = Budget(BUFFER_BYTES - self.bytes);
        serde_json::to_writer(&mut budget, &chunk).map_err(|_| Fault::Broken)?;
        self.bytes = BUFFER_BYTES - budget.0;
        // 非流式格式错误属于最终响应。仍接收结束原因和用量，不能提前取消上游、
        // 触发换机重放或将节点置于冷却。超出缓存预算仍在上面立即停止。
        if self.aggregate.as_mut().is_some_and(|value| value.push(&chunk).is_err()) {
            self.aggregate = None;
        }
        Ok(())
    }

    pub(super) fn prepare_replay(&mut self) -> bool {
        if self.handed_off {
            return false;
        }
        self.aggregate = Some(Aggregator::default());
        self.bytes = 0;
        true
    }

    pub(super) fn flush(&mut self, input: &Input<'_>, clock: &dyn Clock) -> Result<(), Fault> {
        if self.bytes != 0 {
            input.check(clock.now())?;
            let chunk = self.aggregate.take().ok_or(Fault::Broken)?.into_chunk()?;
            self.bytes = 0;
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
