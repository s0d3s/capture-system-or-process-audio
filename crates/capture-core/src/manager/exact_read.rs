use super::*;

type Step = (ReadResult, MixedBlockMetadata);

pub(super) struct ExactReadAccumulator<'a> {
    dst: &'a mut [u8],
    stride: usize,
    requested: usize,
    deadline: Option<u64>,
    filled: usize,
    metadata: Option<MixedBlockMetadata>,
    first: Option<crate::reads::PacketAnchor>,
    last: Option<crate::reads::PacketAnchor>,
}

impl<'a> ExactReadAccumulator<'a> {
    #[inline]
    pub(super) fn new<C: ReadClock>(
        stage: &mut OutputStage,
        dst: &'a mut [u8],
        frames: usize,
        wait: CallerWait,
        clock: &mut C,
    ) -> Result<Self, ReadError> {
        let stride = stage.output_format().bytes_per_frame();
        let bytes = frames
            .max(1)
            .checked_mul(stride)
            .ok_or(ReadError::InvalidDestination)?;
        let dst = dst.get_mut(..bytes).ok_or(ReadError::InvalidDestination)?;
        let mut acc = Self {
            dst,
            stride,
            requested: frames.max(1),
            filled: 0,
            metadata: None,
            first: None,
            last: None,
            deadline: match wait {
                CallerWait::Bounded(d) => Some(
                    clock
                        .now_ns()
                        .saturating_add(d.as_nanos().min(u128::from(u64::MAX)) as u64),
                ),
                _ => None,
            },
        };
        if stage.has_pending_real_output()
            && let Some((result, meta)) = stage.try_pop_pending_into(acc.dst, frames)?
        {
            acc.append(&result, meta);
        }
        Ok(acc)
    }

    #[inline]
    pub(super) fn emit(
        &mut self,
        stage: &mut OutputStage,
        op: StageEmitOp,
    ) -> Result<Option<Step>, ReadError> {
        let remaining = self.requested - self.filled;
        let tail = &mut self.dst[self.filled * self.stride..];
        match op {
            StageEmitOp::Deliver(frames, meta) => {
                if self
                    .metadata
                    .is_some_and(|m| m.synthesized_silence != meta.synthesized_silence)
                {
                    stage.stage_all_pending(frames, meta);
                    return Ok(Some((empty_read_result(PartialReason::Complete), meta)));
                }
                stage.finish_into(tail, frames, remaining, meta).map(Some)
            }
            StageEmitOp::PopPending => {
                if let Some(meta) = self.metadata
                    && stage
                        .pending_synthesized_silence()
                        .is_some_and(|sil| sil != meta.synthesized_silence)
                {
                    return Ok(Some((empty_read_result(PartialReason::Complete), meta)));
                }
                stage.try_pop_pending_into(tail, remaining)
            }
        }
    }

    #[inline]
    fn append(&mut self, result: &ReadResult, meta: MixedBlockMetadata) {
        let adjust = |mut packet: crate::reads::PacketAnchor| {
            packet.output_offset = packet.output_offset.saturating_add(self.filled);
            packet
        };
        if self.first.is_none() {
            self.first = result.first_packet.map(adjust);
        }
        if let Some(last) = result.last_packet {
            self.last = Some(adjust(last));
        }
        self.filled += result.frames;
        match &mut self.metadata {
            Some(previous) => merge_mixed_metadata(previous, meta),
            None => self.metadata = Some(meta),
        }
    }

    #[inline]
    pub(super) fn run<C: ReadClock>(
        mut self,
        wait: CallerWait,
        clock: &mut C,
        mut schedule: impl FnMut(&mut Self, usize, CallerWait, &mut C) -> Result<Step, ReadError>,
    ) -> Result<Step, ReadError> {
        let requested = self.requested;
        let mut result = empty_read_result(PartialReason::Complete);
        while self.filled < requested {
            let step_wait = match self.deadline {
                Some(deadline) => match deadline.saturating_sub(clock.now_ns()) {
                    0 => CallerWait::Zero,
                    ns => CallerWait::Bounded(std::time::Duration::from_nanos(ns)),
                },
                None => wait,
            };
            let remaining = requested - self.filled;
            let (mut step, meta) = schedule(&mut self, remaining, step_wait, clock)?;
            if self.deadline.is_some()
                && matches!(step_wait, CallerWait::Zero)
                && step.reason == PartialReason::WouldBlock
            {
                step.reason = PartialReason::Timeout;
            }
            if self.filled == 0
                && (step.frames == 0
                    || step.frames == requested
                    || step.reason != PartialReason::Complete)
            {
                return Ok((step, meta));
            }
            if step.frames > 0 {
                self.append(&step, meta);
            }
            if step.frames == 0 || step.reason != PartialReason::Complete {
                result.reason = step.reason;
                result.control = step.control;
                break;
            }
        }
        result.frames = self.filled;
        result.first_packet = self.first;
        result.last_packet = self.last;
        result.copies.bytes = (self.filled * self.stride) as u64;
        result.copies.destinations = 1;
        Ok((result, self.metadata.expect("nonempty read has metadata")))
    }
}
