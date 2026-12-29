//! TEST ONLY. Replaces `solana-invoke` when the contract runs on a PC, by using Solana's own test runtime.
//! Enabled only by `test.sh`; it is never part of the contract that goes on-chain.
use solana_program::{account_info::AccountInfo, entrypoint::ProgramResult, instruction::Instruction, program};

pub fn invoke(ix: &Instruction, infos: &[AccountInfo]) -> ProgramResult { program::invoke(ix, infos) }
pub fn invoke_unchecked(ix: &Instruction, infos: &[AccountInfo]) -> ProgramResult { program::invoke_unchecked(ix, infos) }
pub fn invoke_signed(ix: &Instruction, infos: &[AccountInfo], seeds: &[&[&[u8]]]) -> ProgramResult { program::invoke_signed(ix, infos, seeds) }
pub fn invoke_signed_unchecked(ix: &Instruction, infos: &[AccountInfo], seeds: &[&[&[u8]]]) -> ProgramResult { program::invoke_signed_unchecked(ix, infos, seeds) }
