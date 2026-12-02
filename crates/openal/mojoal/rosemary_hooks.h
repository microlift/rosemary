// A buffer callback is guest code on a host audio thread, so Rosemary makes the
// call. See src/lib.rs.
int rosemary_mojoal_buffer_callback(int (*callback)(void *, void *, int), void *userptr, void *data, int bytes);
