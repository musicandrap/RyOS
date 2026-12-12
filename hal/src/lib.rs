#![no_std]
#![feature(alloc_error_handler)]
#![feature(step_trait)]
#![feature(new_range_api)]
#![feature(naked_functions)]
#![feature(sync_unsafe_cell)]
#![feature(allocator_api)]
#![allow(unsafe_op_in_unsafe_fn)]
#![feature(linkage)]
// hal 含预留/WIP 代码;统一 allow(纯编译期,不影响 codegen)。
#![allow(unused_imports)]
#![allow(dead_code)]
#![allow(unused_variables)]
#![allow(unused_unsafe)]
#![allow(unused_parens)]
#![allow(unused_mut)]
#![allow(non_camel_case_types)]
#![allow(non_upper_case_globals)]
#![allow(dropping_references)]
#![allow(static_mut_refs)]

extern crate alloc;

mod component;

pub mod board;
pub mod util;

pub use component::*;

mod interface;

pub use interface::*;
