//! Device-created argument encoders. Keep one entry per descriptor, even
//! for large arrays. Argument IDs can have gaps and are not byte offsets.
use super::*;
use metal_translate::ir::{ARGUMENT_HANDLE_SIZE, ARGUMENT_POINTER_SIZE};
use std::collections::HashMap;
use std::ptr::null_mut;

// Argument bytes are guest-writable and may be copied. Never interpret a
// word supplied by the guest as an object pointer or a Vulkan handle.
#[derive(Default)]
pub(crate) struct Token(OnceLock<u64>);

#[static_init::dynamic]
static RESOURCES: Mutex<HashMap<u64, (usize, Kind, usize)>> = Mutex::new(HashMap::new());

impl Token {
    fn register(&self, id: Id, kind: Kind, gpu: &Gpu) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        *self.0.get_or_init(|| {
            let token = NEXT.fetch_add(1, Ordering::Relaxed);
            RESOURCES
                .lock()
                .unwrap()
                .insert(token, (id as usize, kind, std::ptr::from_ref(gpu) as usize));
            token
        })
    }

    pub(crate) fn unregister(&self) {
        if let Some(token) = self.0.get() {
            RESOURCES.lock().unwrap().remove(token);
        }
    }
}

/// A +1 reference, held until the command buffer takes ownership.
pub(crate) fn resolve(token: u64, kind: Kind, gpu: &Gpu) -> Option<Id> {
    let resources = RESOURCES.lock().unwrap();
    let &(address, actual, owner) = resources.get(&token)?;
    if actual != kind || owner != std::ptr::from_ref(gpu) as usize {
        return None;
    }
    let id = address as Id;
    // SAFETY: every resource unregisters under this lock before freeing storage.
    unsafe { objc::arc::try_retain_inline(id) }.then_some(id)
}

const DESCRIPTOR: &std::ffi::CStr = c"MTLArgumentDescriptor";
const ENCODER: &std::ffi::CStr = c"RosemaryMTLArgumentEncoder";
pub(super) const TEXTURE: u64 = 58;
pub(super) const SAMPLER: u64 = 59;
pub(super) const POINTER: u64 = 60;
const TEXTURE_BUFFER: u64 = 9;
const WRITE_ONLY: u64 = 2;

#[derive(Clone, Copy)]
pub(super) struct Descriptor {
    pub data_type: u64,
    pub index: u64,
    pub array_length: u64,
    pub access: u64,
    pub texture_type: u64,
    pub constant_alignment: u64,
}

impl Default for Descriptor {
    fn default() -> Self {
        Self {
            data_type: 0,
            index: 0,
            array_length: 0,
            access: 0,
            texture_type: MTL_TEXTURE_TYPE_2D,
            constant_alignment: 0,
        }
    }
}

pub(super) fn install() {
    let class = object::register::<Descriptor>(DESCRIPTOR);
    methods!(class.metaclass(), {
        "argumentDescriptor" => descriptor, c"@16@0:8";
    });
    methods!(class, {
        "init" => init, c"@16@0:8";
        "copyWithZone:" => copy, c"@24@0:8^{_NSZone=}16";
    });
    macro_rules! property {
        ($field:ident, $get:literal, $set:literal) => {{
            unsafe extern "C" fn get(id:Id, _:Sel)->u64 { unsafe { object::body_ref::<Descriptor>(id) }.$field }
            unsafe extern "C" fn set(id:Id, _:Sel, value:u64) { unsafe { object::body::<Descriptor>(id) }.$field=value; }
            methods!(class, {
                $get => get, c"Q16@0:8";
                $set => set, c"v24@0:8Q16";
            });
        }};
    }
    property!(data_type, "dataType", "setDataType:");
    property!(index, "index", "setIndex:");
    property!(array_length, "arrayLength", "setArrayLength:");
    property!(access, "access", "setAccess:");
    property!(texture_type, "textureType", "setTextureType:");
    property!(
        constant_alignment,
        "constantBlockAlignment",
        "setConstantBlockAlignment:"
    );

    let class = object::register::<Encoder>(ENCODER);
    methods!(class, {
        "device" => device, c"@16@0:8";
        "label" => zero, c"@16@0:8";
        "setLabel:" => no_op, c"v24@0:8@16";
        "encodedLength" => length, c"Q16@0:8";
        "alignment" => alignment, c"Q16@0:8";
        "setArgumentBuffer:offset:" => bind, c"v32@0:8@16Q24";
        "setArgumentBuffer:startOffset:arrayElement:" => bind_element, c"v40@0:8@16Q24Q32";
        "constantDataAtIndex:" => constant, c"^v24@0:8Q16";
        "setBuffer:offset:atIndex:" => buffer, c"v40@0:8@16Q24Q32";
        "setTexture:atIndex:" => texture, c"v32@0:8@16Q24";
        "setSamplerState:atIndex:" => sampler, c"v32@0:8@16Q24";
        "setBuffers:offsets:withRange:" => buffers, c"v48@0:8^@16^Q24{_NSRange=QQ}32";
        "setTextures:withRange:" => textures, c"v40@0:8^@16{_NSRange=QQ}24";
        "setSamplerStates:withRange:" => samplers, c"v40@0:8^@16{_NSRange=QQ}24";
        "dealloc" => dealloc, c"v16@0:8";
    });
}

unsafe extern "C" fn descriptor(_: Id, _: Sel) -> Id {
    objc::arc::autorelease(object::make(DESCRIPTOR, Descriptor::default()))
}

unsafe extern "C" fn init(id: Id, _: Sel) -> Id {
    unsafe { object::init(id, Descriptor::default()) };
    id
}

unsafe extern "C" fn copy(id: Id, _: Sel, _: *mut std::ffi::c_void) -> Id {
    object::make(DESCRIPTOR, *unsafe { object::body_ref::<Descriptor>(id) })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Constant,
    Buffer,
    Texture,
    Sampler,
}

struct Field {
    index: u64,
    kind: Kind,
    offset: u64,
    stride: u64,
    end: u64,
}

struct Layout {
    fields: Vec<Field>,
    length: u64,
    alignment: u64,
}

fn field_layout(ty: u64) -> Option<(Kind, u64, u64)> {
    use metal_translate::{MTL_DATA_TYPE_FLOAT, MTL_DATA_TYPE_HALF};
    let handle = u64::from(ARGUMENT_HANDLE_SIZE);
    match ty {
        POINTER => return Some((Kind::Buffer, u64::from(ARGUMENT_POINTER_SIZE), handle)),
        TEXTURE => return Some((Kind::Texture, handle, handle)),
        SAMPLER => return Some((Kind::Sampler, handle, handle)),
        _ => {}
    }
    // Matrix enums are column-major groups of 2, 3 and 4 row vectors.
    for (base, width) in [(MTL_DATA_TYPE_FLOAT, 4), (MTL_DATA_TYPE_HALF, 2)] {
        let first = base + 4;
        if (first..first + 9).contains(&ty) {
            let columns = 2 + (ty - first) / 3;
            let align = width * (2 + (ty - first) % 3).next_power_of_two();
            return Some((Kind::Constant, columns * align, align));
        }
    }
    // Three-lane vectors occupy a four-lane slot in buffer memory.
    let size = (metal_translate::metal_data_type_size(ty)? as u64).next_power_of_two();
    Some((Kind::Constant, size, size))
}

impl Layout {
    fn new(descriptors: impl Iterator<Item = Descriptor>) -> Result<Self, &'static str> {
        let mut fields = Vec::new();
        let mut length = 0u64;
        let mut alignment = 1;
        let mut end = 0;
        for d in descriptors {
            let (kind, stride, natural) =
                field_layout(d.data_type).ok_or("unsupported argument data type")?;
            if d.index < end || d.access > WRITE_ONLY || d.texture_type > TEXTURE_BUFFER {
                return Err("invalid argument index, access or texture type");
            }
            if d.constant_alignment != 0
                && (kind != Kind::Constant || !d.constant_alignment.is_power_of_two())
            {
                return Err("invalid constant block alignment");
            }
            let count = d.array_length.max(1);
            let overflow = "argument layout exceeds Metal limits";
            end = d.index.checked_add(count).ok_or(overflow)?;
            if end > u32::MAX as u64 || d.constant_alignment > u32::MAX as u64 {
                return Err(overflow);
            }
            let align = natural.max(d.constant_alignment);
            alignment = alignment.max(align);
            let offset = length.next_multiple_of(align);
            length = offset + stride * count;
            if length > u32::MAX as u64 {
                return Err(overflow);
            }
            fields.push(Field {
                index: d.index,
                kind,
                offset,
                stride,
                end,
            });
        }
        if fields.is_empty() {
            return Err("empty argument list");
        }
        Ok(Self {
            fields,
            length: length.next_multiple_of(alignment),
            alignment,
        })
    }

    fn of_buffer(buffer: &metal_translate::ir::ArgumentBuffer) -> Self {
        use metal_translate::ir::ResourceKind;
        let fields = buffer.members.iter().map(|member| Field {
            index: u64::from(member.id),
            kind: match member.resource {
                Some(ResourceKind::Texture) => Kind::Texture,
                Some(ResourceKind::Sampler) => Kind::Sampler,
                Some(_) => Kind::Buffer,
                None => Kind::Constant,
            },
            offset: u64::from(member.offset),
            stride: u64::from(member.stride),
            end: u64::from(member.id) + u64::from(member.count),
        });
        Self {
            fields: fields.collect(),
            length: u64::from(buffer.size),
            alignment: u64::from(buffer.alignment),
        }
    }

    fn offset(&self, index: u64, kind: Kind) -> Option<u64> {
        let field = self
            .fields
            .get(self.fields.partition_point(|f| f.end <= index))?;
        let element = index.checked_sub(field.index)?;
        (field.kind == kind).then_some(field.offset + element * field.stride)
    }
}

struct Encoder {
    device: Id,
    layout: Layout,
    target: Id,
    start: u64,
    #[cfg(target_os = "macos")]
    native: Option<native::argument::HostEncoder>,
}

pub(super) unsafe extern "C" fn new_encoder(device: Id, _: Sel, arguments: Id) -> Id {
    let Some(array) = (unsafe { corefoundation::collections::array(arguments as CFTypeRef) })
    else {
        return null_mut();
    };
    if !array
        .values
        .iter()
        .all(|&id| object::is_kind(id as Id, DESCRIPTOR))
    {
        return null_mut();
    }
    let descriptors = array
        .values
        .iter()
        .map(|&id| *unsafe { object::body_ref::<Descriptor>(id as Id) });
    let layout = match Layout::new(descriptors.clone()) {
        Ok(layout) => layout,
        Err(reason) => {
            eprintln!("rosemary: metal: newArgumentEncoderWithArguments: {reason}");
            return null_mut();
        }
    };
    #[cfg(target_os = "macos")]
    let native = if object::is_kind(device, c"RosemaryNativeMTLDevice") {
        let Some(host) = native::argument::HostEncoder::new(device, descriptors) else {
            return null_mut();
        };
        Some(host)
    } else {
        None
    };
    object::make(
        ENCODER,
        Encoder {
            device: objc::arc::retain(device),
            layout,
            target: null_mut(),
            start: 0,
            #[cfg(target_os = "macos")]
            native,
        },
    )
}

/// `-[MTLFunction newArgumentEncoderWithBufferIndex:]`.
pub(super) unsafe extern "C" fn new_function_encoder(function: Id, _: Sel, index: u64) -> Id {
    // SAFETY: a `RosemaryMTLFunction`, which holds its library.
    let function = unsafe { object::body_ref::<Function>(function) };
    let buffer = unsafe { function.artifact() }.and_then(|artifact| {
        artifact
            .argument_buffers
            .iter()
            .find(|buffer| u64::from(buffer.index) == index)
    });
    let Some(buffer) = buffer else {
        eprintln!(
            "rosemary: metal: {} takes no argument buffer at index {index}",
            function.name
        );
        return null_mut();
    };
    // SAFETY: the function's library is alive.
    let device = unsafe { object::body_ref::<Library>(function.library) }.device;
    object::make(
        ENCODER,
        Encoder {
            device: objc::arc::retain(device),
            layout: Layout::of_buffer(buffer),
            target: null_mut(),
            start: 0,
            #[cfg(target_os = "macos")]
            native: None,
        },
    )
}

unsafe extern "C" fn device(id: Id, _: Sel) -> Id {
    unsafe { object::body_ref::<Encoder>(id) }.device
}

unsafe extern "C" fn length(id: Id, _: Sel) -> u64 {
    unsafe { object::body_ref::<Encoder>(id) }.length()
}

unsafe extern "C" fn alignment(id: Id, _: Sel) -> u64 {
    unsafe { object::body_ref::<Encoder>(id) }.alignment()
}

unsafe extern "C" fn dealloc(id: Id, _: Sel) {
    let e = unsafe { object::body::<Encoder>(id) };
    objc::arc::release(e.target);
    objc::arc::release(e.device);
    unsafe { std::ptr::drop_in_place(e) };
    objc::arc::finalize(id);
}

impl Encoder {
    fn length(&self) -> u64 {
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.native {
            return host.length;
        }
        self.layout.length
    }

    fn alignment(&self) -> u64 {
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.native {
            return host.alignment;
        }
        self.layout.alignment
    }

    fn vk_buffer(&self, id: Id) -> Option<&resource::Buffer> {
        if !object::is_kind(id, c"RosemaryMTLBuffer") {
            return None;
        }
        let b = unsafe { object::body_ref::<resource::Buffer>(id) };
        std::ptr::eq(b.gpu, gpu_of(self.device)?).then_some(b)
    }

    fn bind(&mut self, target: Id, start: u64, element: u64) {
        // A failed rebind must not redirect later writes into the old buffer.
        let target = if !target.is_null() && self.select(target, start, element).is_some() {
            objc::arc::retain(target)
        } else {
            #[cfg(target_os = "macos")]
            if let Some(host) = &self.native {
                host.unbind();
            }
            null_mut()
        };
        objc::arc::release(self.target);
        self.target = target;
    }

    fn select(&mut self, target: Id, start: u64, element: u64) -> Option<()> {
        let start = self.length().checked_mul(element)?.checked_add(start)?;
        let end = start.checked_add(self.length())?;
        if !start.is_multiple_of(self.alignment()) {
            return None;
        }
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.native {
            host.bind(self.device, target, start, end)?;
        } else {
            self.check_target(target, end)?;
        }
        #[cfg(not(target_os = "macos"))]
        self.check_target(target, end)?;
        self.start = start;
        Some(())
    }

    fn check_target(&self, target: Id, end: u64) -> Option<()> {
        let b = self.vk_buffer(target)?;
        (end <= b.inner.length
            && !b.inner.contents.is_null()
            && storage_mode(b.options) != MTL_STORAGE_MODE_PRIVATE)
            .then_some(())
    }

    fn address(&self, offset: u64) -> *mut u8 {
        let b = unsafe { object::body_ref::<resource::Buffer>(self.target) };
        unsafe { b.inner.contents.add((self.start + offset) as usize) }
    }

    fn write(&self, kind: Kind, index: u64, id: Id, offset: u64) -> Option<()> {
        if self.target.is_null() {
            return None;
        }
        let at = self.layout.offset(index, kind)?;
        #[cfg(target_os = "macos")]
        if let Some(host) = &self.native {
            return host.write(self.device, kind, index, id, offset);
        }
        let gpu = gpu_of(self.device)?;
        let handle = if id.is_null() {
            0
        } else {
            match kind {
                Kind::Buffer => {
                    let b = self.vk_buffer(id)?;
                    if offset >= b.inner.length {
                        return None;
                    }
                    b.argument.register(id, kind, gpu)
                }
                Kind::Texture if object::is_kind(id, c"RosemaryMTLTexture") => {
                    let t = unsafe { object::body_ref::<resource::Texture>(id) };
                    if !std::ptr::eq(t.gpu, gpu) {
                        return None;
                    }
                    t.argument.register(id, kind, gpu)
                }
                Kind::Sampler if object::is_kind(id, c"RosemaryMTLSamplerState") => {
                    let s = unsafe { object::body_ref::<resource::SamplerState>(id) };
                    if !std::ptr::eq(s.gpu, gpu) {
                        return None;
                    }
                    s.argument.register(id, kind, gpu)
                }
                _ => return None,
            }
        };
        let dst = self.address(at).cast::<u64>();
        unsafe {
            dst.write_unaligned(handle);
            if kind == Kind::Buffer {
                dst.add(1)
                    .write_unaligned(if id.is_null() { 0 } else { offset })
            }
        }
        Some(())
    }
}

unsafe extern "C" fn bind(id: Id, _: Sel, target: Id, start: u64) {
    unsafe { object::body::<Encoder>(id) }.bind(target, start, 0);
}

unsafe extern "C" fn bind_element(id: Id, _: Sel, target: Id, start: u64, element: u64) {
    unsafe { object::body::<Encoder>(id) }.bind(target, start, element);
}

unsafe extern "C" fn constant(id: Id, _: Sel, index: u64) -> *mut u8 {
    let e = unsafe { object::body_ref::<Encoder>(id) };
    if e.target.is_null() {
        return null_mut();
    }
    let Some(offset) = e.layout.offset(index, Kind::Constant) else {
        return null_mut();
    };
    #[cfg(target_os = "macos")]
    if let Some(host) = &e.native {
        return host.constant(index);
    }
    e.address(offset)
}

unsafe extern "C" fn buffer(id: Id, _: Sel, value: Id, offset: u64, index: u64) {
    unsafe { object::body_ref::<Encoder>(id) }.write(Kind::Buffer, index, value, offset);
}

unsafe extern "C" fn texture(id: Id, _: Sel, value: Id, index: u64) {
    unsafe { object::body_ref::<Encoder>(id) }.write(Kind::Texture, index, value, 0);
}

unsafe extern "C" fn sampler(id: Id, _: Sel, value: Id, index: u64) {
    unsafe { object::body_ref::<Encoder>(id) }.write(Kind::Sampler, index, value, 0);
}

unsafe fn range(
    id: Id,
    kind: Kind,
    values: *const Id,
    offsets: *const u64,
    start: u64,
    count: u64,
) {
    if values.is_null() || (kind == Kind::Buffer && offsets.is_null()) {
        return;
    }
    let e = unsafe { object::body_ref::<Encoder>(id) };
    let Some(end) = start.checked_add(count) else {
        return;
    };
    for (i, index) in (start..end).enumerate() {
        if e.layout.offset(index, kind).is_none() {
            return;
        }
        let offset = if offsets.is_null() {
            0
        } else {
            unsafe { *offsets.add(i) }
        };
        e.write(kind, index, unsafe { *values.add(i) }, offset);
    }
}

unsafe extern "C" fn buffers(
    id: Id,
    _: Sel,
    values: *const Id,
    offsets: *const u64,
    start: u64,
    count: u64,
) {
    unsafe { range(id, Kind::Buffer, values, offsets, start, count) }
}

unsafe extern "C" fn textures(id: Id, _: Sel, values: *const Id, start: u64, count: u64) {
    unsafe { range(id, Kind::Texture, values, std::ptr::null(), start, count) }
}

unsafe extern "C" fn samplers(id: Id, _: Sel, values: *const Id, start: u64, count: u64) {
    unsafe { range(id, Kind::Sampler, values, std::ptr::null(), start, count) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argument_encoder_pads_vector_arrays_and_aligned_constants() {
        let vectors = Descriptor {
            data_type: metal_translate::MTL_DATA_TYPE_FLOAT + 2,
            array_length: 2,
            ..Descriptor::default()
        };
        let scalar = Descriptor {
            index: 5,
            data_type: metal_translate::MTL_DATA_TYPE_UINT,
            constant_alignment: 64,
            ..Descriptor::default()
        };
        let layout = Layout::new([vectors, scalar].into_iter()).unwrap();
        assert_eq!(layout.offset(1, Kind::Constant), Some(16));
        assert_eq!(layout.offset(2, Kind::Constant), None);
        assert_eq!(layout.offset(5, Kind::Constant), Some(64));
        assert_eq!(layout.length, 128);
    }

    #[test]
    fn argument_encoder_rejects_overlapping_or_overflowing_ranges() {
        let array = Descriptor {
            data_type: TEXTURE,
            array_length: 2,
            ..Descriptor::default()
        };
        for index in [1, u64::MAX] {
            assert!(Layout::new([array, Descriptor { index, ..array }].into_iter()).is_err());
        }
        assert!(Layout::new([Descriptor::default()].into_iter()).is_err());
    }
}
