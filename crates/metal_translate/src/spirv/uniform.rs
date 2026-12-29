//! Constant buffers a Vulkan uniform buffer can carry.
//!
//! Metal has one kind of buffer and Vulkan two. A storage buffer can be what
//! any Metal buffer is; a uniform buffer is of a size the shader declares, and
//! only read, which some hardware reads through a faster path. A buffer
//! argument declares no size, so one is a uniform buffer only where every use
//! of it is a read inside the first value it points at.

use std::collections::HashMap;

use super::emit::small_storage_widths;
use super::{TargetProfile, type_stride};
use crate::ir::{
    Access, AddressSpace, Function, InstructionKind, Operand, Resource, ResourceKind, Type,
    ValueId, instruction_operands, terminator_operands,
};

/// The size of the uniform buffer `resource` can be on `target`, if it can.
pub(super) fn block_size(
    function: &Function,
    resource: &Resource,
    target: &TargetProfile,
) -> Option<u32> {
    if resource.kind != ResourceKind::Buffer
        || resource.access != Access::Read
        || resource.argument_offset.is_some()
        || resource.count != 1
    {
        return None;
    }
    let parameter = function.parameters.get(resource.argument as usize)?;
    let Type::Pointer {
        space: AddressSpace::Constant,
        pointee,
    } = &parameter.ty
    else {
        return None;
    };
    let size = type_stride(pointee).ok()?;
    if size == 0 || size > target.max_uniform_buffer_range {
        return None;
    }
    let mut widths = Default::default();
    small_storage_widths(pointee, &mut widths);
    let admitted = widths.iter().all(|bits| match bits {
        8 => target.uniform_and_storage_buffer8_bit_access,
        _ => target.uniform_and_storage_buffer16_bit_access,
    });
    (admitted && reads_first_value_only(function, parameter.value, pointee)).then_some(size)
}

/// Whether `parameter`, which points at a `pointee`, is only read, and only
/// inside the first `pointee`.
fn reads_first_value_only(function: &Function, parameter: ValueId, pointee: &Type) -> bool {
    let mut pointers = HashMap::from([(parameter, pointee)]);
    let instructions = || function.blocks.iter().flat_map(|block| &block.instructions);
    // Definitions come before uses in the block order, except a phi's, which
    // the second pass meets with every pointer known.
    for instruction in instructions() {
        let (InstructionKind::ElementAddress { pointer, .. }
        | InstructionKind::BufferAddress { pointer, .. }
        | InstructionKind::FieldAddress { pointer, .. }) = &instruction.kind
        else {
            continue;
        };
        if let (Operand::Value(base), Some(result)) = (pointer, instruction.result)
            && pointers.contains_key(base)
            && let Some(Type::Pointer { pointee, .. }) = function.values.get(result.0 as usize)
        {
            pointers.insert(result, pointee);
        }
    }
    let known = |operand: &Operand| match operand {
        Operand::Value(value) => pointers.get(value).copied(),
        _ => None,
    };
    let inside = instructions().all(|instruction| match &instruction.kind {
        InstructionKind::Load { .. } => true,
        InstructionKind::ElementAddress { pointer, index } => match known(pointer) {
            Some(_) if *pointer == Operand::Value(parameter) => constant(index) == Some(0),
            Some(pointee) => stays_inside(pointee, [constant(index)]),
            None => true,
        },
        InstructionKind::BufferAddress { pointer, indices } => match known(pointer) {
            Some(pointee) => indices.split_first().is_some_and(|(first, rest)| {
                constant(first) == Some(0) && stays_inside(pointee, rest.iter().map(constant))
            }),
            None => true,
        },
        InstructionKind::FieldAddress { pointer, indices } => match known(pointer) {
            Some(pointee) => {
                stays_inside(pointee, indices.iter().map(|index| Some(u64::from(*index))))
            }
            None => true,
        },
        kind => instruction_operands(kind)
            .into_iter()
            .all(|operand| known(operand).is_none()),
    });
    inside
        && function
            .blocks
            .iter()
            .flat_map(|block| terminator_operands(&block.terminator))
            .all(|operand| known(operand).is_none())
}

fn constant(operand: &Operand) -> Option<u64> {
    match operand {
        Operand::Integer { value, .. } => Some(*value),
        _ => None,
    }
}

/// Whether `indices`, `None` where only the running shader knows one, select
/// something inside a `ty`.
///
/// An array of one indexed by a running shader is how a declaration says that
/// any number of elements follow.
fn stays_inside(mut ty: &Type, indices: impl IntoIterator<Item = Option<u64>>) -> bool {
    for index in indices {
        ty = match (ty, index) {
            (Type::Struct(structure), Some(index)) => match structure.fields.get(index as usize) {
                Some(field) => &field.ty,
                None => return false,
            },
            (Type::Array { element, count }, Some(index)) if index < u64::from(*count) => element,
            (Type::Array { element, count }, None) if *count > 1 => element,
            (Type::Vector { element, lanes }, Some(index)) if index < u64::from(*lanes) => element,
            (Type::Vector { element, .. }, None) => element,
            _ => return false,
        };
    }
    true
}

/// A module with its uniform buffers declared as storage buffers, for a
/// binding a uniform buffer cannot have.
pub fn uniforms_as_storage(words: &[u32]) -> Vec<u32> {
    use rspirv::spirv::{Op, StorageClass};
    const HEADER_WORDS: usize = 5;
    let mut words = words.to_vec();
    let mut at = HEADER_WORDS;
    while let Some(&header) = words.get(at) {
        let class = match header & 0xffff {
            op if op == Op::TypePointer as u32 => Some(at + 2),
            op if op == Op::Variable as u32 => Some(at + 3),
            _ => None,
        };
        if let Some(class) = class.and_then(|class| words.get_mut(class))
            && *class == StorageClass::Uniform as u32
        {
            *class = StorageClass::StorageBuffer as u32;
        }
        at += (header >> 16).max(1) as usize;
    }
    words
}
