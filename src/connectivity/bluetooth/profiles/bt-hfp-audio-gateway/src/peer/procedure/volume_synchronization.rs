// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{Procedure, ProcedureError, ProcedureMarker, ProcedureRequest};

use at_commands as at;

use crate::peer::service_level_connection::SlcState;
use crate::peer::slc_request::SlcRequest;
use crate::peer::update::AgUpdate;

/// Represents the current state of the Hf procedure to report its volume level as defined in
/// HFP v1.8, Section 4.29.2.
#[derive(Debug, PartialEq, Clone, Copy)]
enum State {
    /// Initial state of the Procedure.
    Start,
    /// A report has been received from the HF containing its volume level.
    SetRequest,
    /// Terminal state of the procedure.
    Terminated,
}

impl State {
    /// Transition to the next state in the VolumeSynchronization procedure.
    fn transition(&mut self) {
        match *self {
            Self::Start => *self = Self::SetRequest,
            Self::SetRequest => *self = Self::Terminated,
            Self::Terminated => *self = Self::Terminated,
        }
    }
}

/// The HF may report its speaker and microphone volume levels via this procedure. See HFP v1.8,
/// Section 4.29.2.
///
/// This procedure is implemented from the perspective of the AG. Namely, outgoing `requests`
/// typically request information about the current state of the AG, to be sent to the remote
/// peer acting as the HF.
#[derive(Debug)]
pub struct VolumeSynchronizationProcedure {
    /// The current state of the procedure
    state: State,
}

impl Default for VolumeSynchronizationProcedure {
    fn default() -> Self {
        Self { state: State::Start }
    }
}

impl VolumeSynchronizationProcedure {
    /// Create a new VolumeSynchronization procedure in the Start state.
    pub fn new() -> Self {
        Self { state: State::Start }
    }
}

impl Procedure for VolumeSynchronizationProcedure {
    fn marker(&self) -> ProcedureMarker {
        ProcedureMarker::VolumeSynchronization
    }

    // TODO(https://fxbug.dev/42152169): This procedure is a good example of some room for improvement in the
    // procedure design. See bug for details.
    fn hf_update(&mut self, update: at::Command, _state: &mut SlcState) -> ProcedureRequest {
        let (level, is_speaker) = match (self.state, &update) {
            (State::Start, at::Command::Vgs { level }) => (*level, true),
            (State::Start, at::Command::Vgm { level }) => (*level, false),
            _ => return ProcedureError::UnexpectedHf(update).into(),
        };
        let Ok(level) = level.try_into() else {
            self.state = State::Terminated;
            return ProcedureError::InvalidHfArgument(update).into();
        };
        self.state.transition();
        let response = Box::new(|| AgUpdate::Ok);
        let request = if is_speaker {
            SlcRequest::SpeakerVolumeSynchronization { level, response }
        } else {
            SlcRequest::MicrophoneVolumeSynchronization { level, response }
        };
        request.into()
    }

    fn ag_update(&mut self, update: AgUpdate, _state: &mut SlcState) -> ProcedureRequest {
        match (self.state, update) {
            (State::SetRequest, update @ AgUpdate::Ok) => {
                self.state.transition();
                update.into()
            }
            (_, update) => ProcedureError::UnexpectedAg(update).into(),
        }
    }

    fn is_terminated(&self) -> bool {
        self.state == State::Terminated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;

    #[test]
    fn correct_marker() {
        let marker = VolumeSynchronizationProcedure::new().marker();
        assert_eq!(marker, ProcedureMarker::VolumeSynchronization);
    }

    #[test]
    fn procedure_handles_invalid_messages() {
        let mut proc = VolumeSynchronizationProcedure::new();
        let req = proc.hf_update(at::Command::CindRead {}, &mut SlcState::default());
        assert_matches!(req, ProcedureRequest::Error(err) if matches!(*err, ProcedureError::UnexpectedHf(_)));

        let req = proc.ag_update(AgUpdate::ThreeWaySupport, &mut SlcState::default());
        assert_matches!(req, ProcedureRequest::Error(err) if matches!(*err, ProcedureError::UnexpectedAg(_)));
    }

    #[test]
    fn procedure_handles_invalid_level_values() {
        let mut proc = VolumeSynchronizationProcedure::new();
        let req = proc.hf_update(at::Command::Vgs { level: 16 }, &mut SlcState::default());
        assert_matches!(req, ProcedureRequest::Error(err) if matches!(*err, ProcedureError::InvalidHfArgument(_)));
        assert!(proc.is_terminated());

        let mut proc = VolumeSynchronizationProcedure::new();
        let req = proc.hf_update(at::Command::Vgm { level: 16 }, &mut SlcState::default());
        assert_matches!(req, ProcedureRequest::Error(err) if matches!(*err, ProcedureError::InvalidHfArgument(_)));
        assert!(proc.is_terminated());
    }

    #[test]
    fn procedure_with_speaker_gain() {
        let mut proc = VolumeSynchronizationProcedure::new();
        let req = proc.hf_update(at::Command::Vgs { level: 1 }, &mut SlcState::default());
        let update = match req {
            ProcedureRequest::Request(SlcRequest::SpeakerVolumeSynchronization {
                level,
                response,
            }) if level == 1u8.try_into().unwrap() => response(),
            x => panic!("Unexpected message: {:?}", x),
        };
        let req = proc.ag_update(update, &mut SlcState::default());
        assert_matches!(
            req,
            ProcedureRequest::SendMessages(msgs) if msgs == vec![at::Response::Ok]
        );
        assert!(proc.is_terminated());
    }

    #[test]
    fn procedure_with_microphone_gain() {
        let mut proc = VolumeSynchronizationProcedure::new();
        let req = proc.hf_update(at::Command::Vgm { level: 1 }, &mut SlcState::default());
        let update = match req {
            ProcedureRequest::Request(SlcRequest::MicrophoneVolumeSynchronization {
                level,
                response,
            }) if level == 1u8.try_into().unwrap() => response(),
            x => panic!("Unexpected message: {:?}", x),
        };
        let req = proc.ag_update(update, &mut SlcState::default());
        assert_matches!(
            req,
            ProcedureRequest::SendMessages(msgs) if msgs == vec![at::Response::Ok]
        );
        assert!(proc.is_terminated());
    }
}
