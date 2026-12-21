use super::*;
use crate::argument::{Descriptor, Kind};

pub(crate) struct HostEncoder {
    host: HostId,
    pub length: u64,
    pub alignment: u64,
}

impl Drop for HostEncoder {
    fn drop(&mut self) {
        unsafe { host_release(self.host) }
    }
}

fn buffer(device: Id, id: Id, end: u64) -> Option<HostId> {
    if !object::is_kind(id, c"RosemaryNativeMTLBuffer") {
        return None;
    }
    let b = unsafe { object::body_ref::<NativeBuffer>(id) };
    (b.device == device && end <= unsafe { host_send_u64(b.host, sel(c"length")) })
        .then_some(b.host)
}

impl HostEncoder {
    pub(crate) fn new(device: Id, fields: impl Iterator<Item = Descriptor>) -> Option<Self> {
        let _pool = HostPool::new();
        unsafe {
            let class = host_get_class(c"MTLArgumentDescriptor".as_ptr());
            let array = host_send_id(host_get_class(c"NSMutableArray".as_ptr()), sel(c"array"));
            if array.is_null() || class.is_null() {
                return None;
            }
            for d in fields {
                let desc = host_send_id(class, sel(c"argumentDescriptor"));
                if desc.is_null() {
                    return None;
                }
                for (name, value) in [
                    (c"setDataType:", d.data_type),
                    (c"setIndex:", d.index),
                    (c"setArrayLength:", d.array_length),
                    (c"setAccess:", d.access),
                    (c"setTextureType:", d.texture_type),
                    (c"setConstantBlockAlignment:", d.constant_alignment),
                ] {
                    host_send_void_u64(desc, sel(name), value);
                }
                host_send_void_id(array, sel(c"addObject:"), desc);
            }
            let host = host_send_id_id(
                object::body_ref::<NativeDevice>(device).host,
                sel(c"newArgumentEncoderWithArguments:"),
                array,
            );
            if host.is_null() {
                return None;
            }
            let encoder = Self {
                host,
                length: host_send_u64(host, sel(c"encodedLength")),
                alignment: host_send_u64(host, sel(c"alignment")),
            };
            (encoder.length != 0 && encoder.alignment != 0).then_some(encoder)
        }
    }

    pub(crate) fn bind(&self, device: Id, id: Id, start: u64, end: u64) -> Option<()> {
        let host = buffer(device, id, end)?;
        unsafe {
            if host_send_u64(host, sel(c"storageMode")) == MTL_STORAGE_MODE_PRIVATE {
                return None;
            }
            host_send_void_id_u64(self.host, sel(c"setArgumentBuffer:offset:"), host, start);
        }
        Some(())
    }

    pub(crate) fn unbind(&self) {
        unsafe {
            host_send_void_id_u64(
                self.host,
                sel(c"setArgumentBuffer:offset:"),
                std::ptr::null_mut(),
                0,
            )
        }
    }

    pub(crate) fn constant(&self, index: u64) -> *mut u8 {
        unsafe { host_constant(self.host, sel(c"constantDataAtIndex:"), index) }
    }

    pub(crate) fn write(
        &self,
        device: Id,
        kind: Kind,
        index: u64,
        id: Id,
        offset: u64,
    ) -> Option<()> {
        let host = if id.is_null() {
            std::ptr::null_mut()
        } else {
            match kind {
                Kind::Buffer => buffer(device, id, offset.checked_add(1)?)?,
                Kind::Texture if object::is_kind(id, c"RosemaryNativeMTLTexture") => {
                    let texture = unsafe { object::body_ref::<texture::NativeTexture>(id) };
                    (texture.device == device).then_some(texture.host)?
                }
                Kind::Sampler if object::is_kind(id, c"RosemaryNativeMTLSamplerState") => {
                    let sampler = unsafe { object::body_ref::<sampler::NativeSampler>(id) };
                    (sampler.device == device && sampler.supports_arguments)
                        .then_some(sampler.host)?
                }
                _ => return None,
            }
        };
        unsafe {
            match kind {
                Kind::Buffer => host_send_void_id_u64_u64(
                    self.host,
                    sel(c"setBuffer:offset:atIndex:"),
                    host,
                    offset,
                    index,
                ),
                Kind::Texture => {
                    host_send_void_id_u64(self.host, sel(c"setTexture:atIndex:"), host, index)
                }
                Kind::Sampler => {
                    host_send_void_id_u64(self.host, sel(c"setSamplerState:atIndex:"), host, index)
                }
                Kind::Constant => return None,
            }
        }
        Some(())
    }
}
