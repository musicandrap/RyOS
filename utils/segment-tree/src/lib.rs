#![no_std]
#![no_main]
#![feature(allocator_api)]
extern crate alloc;

use alloc::{alloc::Global, boxed::Box};
use core::{
    alloc::Allocator,
    ops::{Add, Div, Range, Sub},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RangeSetNodeStatus {
    Empty = 0,
    Half = 1,
    Full = 2,
}

impl RangeSetNodeStatus {
    fn apply(&mut self, op: RangeSetOperation) {
        *self = if let RangeSetOperation::Fill = op {
            Self::Full
        } else {
            Self::Empty
        };
    }

    fn combine(self, oth: Self) -> Self {
        match self == oth {
            true => oth,
            false => Self::Half,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RangeSetOperation {
    Fill,
    Clear,
}

struct RangeSetNode<A: Allocator + Clone> {
    left: Option<Box<RangeSetNode<A>, A>>,
    right: Option<Box<RangeSetNode<A>, A>>,
    status: RangeSetNodeStatus,
}

impl<A: Allocator + Clone> RangeSetNode<A> {
    const fn new(status: RangeSetNodeStatus) -> Self {
        Self {
            left: None,
            right: None,
            status,
        }
    }

    fn operation<U>(&mut self, range: Range<U>, op_range: Range<U>, op: RangeSetOperation, alloc: A)
    where
        U: Ord + Copy + Add<Output = U> + Sub<Output = U> + Div<usize, Output = U>,
    {
        let covered = op_range.start <= range.start && op_range.end >= range.end;
        if let true = covered {
            self.status.apply(op);
            (self.left, self.right) = (None, None);
            return;
        }

        let mid = range.start + (range.end - range.start) / 2;
        match self.left {
            Some(_) => {}
            None => self.left = Some(Box::new_in(Self::new(self.status), alloc.clone())),
        }
        while range.start < op_range.end && mid > op_range.start {
            self.left.as_mut().unwrap().operation(
                range.start..mid,
                op_range.clone(),
                op,
                alloc.clone(),
            );
            break;
        }
        match self.right {
            Some(_) => {}
            None => self.right = Some(Box::new_in(Self::new(self.status), alloc.clone())),
        }
        while mid < op_range.end && range.end > op_range.start {
            self.right.as_mut().unwrap().operation(
                mid..range.end,
                op_range.clone(),
                op,
                alloc.clone(),
            );
            break;
        }

        let lstatus = self.left.as_ref().unwrap().status;
        let rstatus = self.right.as_ref().unwrap().status;

        self.status = lstatus.combine(rstatus);

        if let RangeSetNodeStatus::Empty | RangeSetNodeStatus::Full = self.status {
            (self.left, self.right) = (None, None);
        }
    }

    fn intersect<U>(&self, range: Range<U>, op_range: Range<U>) -> U
    where
        U: Ord + Copy + Add<Output = U> + Sub<Output = U> + Div<usize, Output = U>,
    {
        let zero = range.start - range.start;
        match self.status {
            RangeSetNodeStatus::Full => {
                return range.end.min(op_range.end) - range.start.max(op_range.start);
            }
            RangeSetNodeStatus::Empty => return zero,
            RangeSetNodeStatus::Half => {}
        }
        let mid = range.start + (range.end - range.start) / 2;
        let mut ret = zero;
        ret = match range.start < op_range.end && mid > op_range.start {
            true => {
                ret + self
                    .left
                    .as_ref()
                    .unwrap()
                    .intersect(range.start..mid, op_range.clone())
            }
            false => ret,
        };
        if let (true, node) = (
            mid < op_range.end && range.end > op_range.start,
            &self.right,
        ) {
            ret = ret
                + node
                    .as_ref()
                    .unwrap()
                    .intersect(mid..range.end, op_range.clone());
        }
        ret
    }
}

pub struct RangeSet<U, A = Global>
where
    U: Ord + Copy + Add<Output = U> + Sub<Output = U> + Div<usize, Output = U>,
    A: Allocator + Clone,
{
    root: RangeSetNode<A>,
    range: Range<U>,
    alloc: A,
}

impl<U> RangeSet<U, Global>
where
    U: Ord + Copy + Add<Output = U> + Sub<Output = U> + Div<usize, Output = U>,
{
    pub fn new(range: Range<U>) -> Self {
        Self {
            root: RangeSetNode::new(RangeSetNodeStatus::Empty),
            range,
            alloc: Global,
        }
    }
}

impl<U, A> RangeSet<U, A>
where
    U: Ord + Copy + Add<Output = U> + Sub<Output = U> + Div<usize, Output = U>,
    A: Allocator + Clone,
{
    pub fn new_in(range: Range<U>, alloc: A) -> Self {
        Self {
            root: RangeSetNode::new(RangeSetNodeStatus::Empty),
            range,
            alloc,
        }
    }

    pub fn insert(&mut self, range: Range<U>) {
        match range.is_empty() {
            true => return,
            false => {}
        }
        self.root.operation(
            self.range.clone(),
            range,
            RangeSetOperation::Fill,
            self.alloc.clone(),
        );
    }

    pub fn remove(&mut self, range: Range<U>) {
        match range.is_empty() {
            true => return,
            false => {}
        }
        self.root.operation(
            self.range.clone(),
            range,
            RangeSetOperation::Clear,
            self.alloc.clone(),
        );
    }

    pub fn contains(&self, range: Range<U>) -> bool {
        if let true = range.is_empty() {
            return true;
        }
        let v = self.root.intersect(self.range.clone(), range.clone());
        return matches!(v == range.end - range.start, true);
    }

    pub fn intersects(&self, range: Range<U>) -> bool {
        if let true = range.is_empty() {
            return false;
        }
        let zero = range.start - range.start;
        let v = self.root.intersect(self.range.clone(), range.clone());
        return !matches!(v, x if x == zero);
    }
}
