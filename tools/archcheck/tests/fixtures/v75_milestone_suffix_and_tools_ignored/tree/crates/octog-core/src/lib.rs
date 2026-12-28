pub mod contracts;
pub mod domain;

/// Phase 23-A wires the Background Track; P23-C assigns the Attempt.
pub struct PhaseScope;
pub struct RunnerPhase23;
pub struct P2pSocket;
pub enum Phase { A, B }
pub const PHASE23: u8 = 23;
pub fn phase_run() -> &'static str { "Phase23BackgroundRunner" }
// struct Phase23InComment;