//! The exported names of the C-variadic functions.
//!
//! `csrc/variadic.c` defines them as `hipp_v_*`: rustc exports only Rust
//! functions from a `cdylib`, so each `sqlite3_*` name here is a naked
//! function that jumps to its C body, every argument left in place.

use core::arch::naked_asm;

macro_rules! jump {
    ($($name:ident => $target:ident),* $(,)?) => {
        unsafe extern "C" {
            $(fn $target();)*
        }
        $(
            /// Jumps to the C function that reads the variable arguments.
            ///
            /// # Safety
            ///
            /// As for the function of this name in `sqlite3.h`.
            #[unsafe(no_mangle)]
            #[unsafe(naked)]
            pub unsafe extern "C" fn $name() {
                #[cfg(any(target_arch = "x86_64", target_arch = "x86"))]
                naked_asm!("jmp {}", sym $target);
                #[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
                naked_asm!("b {}", sym $target);
                #[cfg(any(target_arch = "riscv64", target_arch = "riscv32"))]
                naked_asm!("tail {}", sym $target);
            }
        )*
    };
}

jump! {
    sqlite3_mprintf => hipp_v_mprintf,
    sqlite3_vmprintf => hipp_v_vmprintf,
    sqlite3_snprintf => hipp_v_snprintf,
    sqlite3_vsnprintf => hipp_v_vsnprintf,
    sqlite3_str_appendf => hipp_v_str_appendf,
    sqlite3_str_vappendf => hipp_v_str_vappendf,
    sqlite3_log => hipp_v_log,
    sqlite3_config => hipp_v_config,
    sqlite3_db_config => hipp_v_db_config,
}
