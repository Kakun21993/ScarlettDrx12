//! The hooks of the title's two descriptor table fills
//! (`DARNER_TABLEFILL=1`, `darner_gpu::tablefill`). Ported from the port source's
//! `apps/*/src/hooks.rs` (`descriptor_tables`), as entry hooks: the table
//! is noted at the fill's entry, and the bind that takes the note comes
//! after the fill returns, on the same thread.

pub use darner_gpu::tablefill::wanted;

/// Hooks the entries of `descriptor_table_fill` and
/// `cctx_descriptor_table_fill_impl` (`fills`: their addresses and first
/// whole instructions). Both or neither: if the second refuses, the first's
/// note is never taken (nothing is described).
///
/// # Safety
/// The addresses are this build's, in its mapped image, the prologues
/// position independent, and no title code runs yet.
pub unsafe fn install(fills: [(usize, &[u8]); 2]) -> Result<(), String> {
    for (at, prologue) in fills {
        // SAFETY: by the caller's promise.
        unsafe { darner_loader::callhook::hook_entry(at, prologue, fill_entered) }
            .map_err(|e| format!("{at:#x}: {e}"))?;
    }
    darner_gpu::tablefill::placed();
    Ok(())
}

/// At a fill's entry: `fill(binding block, layout, table)`, the table in r8.
unsafe extern "C" fn fill_entered(regs: *mut darner_loader::callhook::Regs) {
    // SAFETY: the thunk's saved registers.
    let table = unsafe { (*regs).r8 };
    darner_gpu::tablefill::filled(table);
}
