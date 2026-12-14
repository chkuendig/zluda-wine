// SPDX-License-Identifier: MIT OR Apache-2.0
extern "C" __global__ void poll_shared_input(
    unsigned int* flag, unsigned int epoch, unsigned long long max_ticks,
    unsigned int* completed, unsigned long long* stats) {
    const unsigned long long start = (unsigned long long)wall_clock64();
    unsigned int ready = 0, polls = 0;
    for (unsigned int i = 0; i < 1000000; ++i) {
        ++polls;
        if (__hip_atomic_load(flag, __ATOMIC_ACQUIRE, __HIP_MEMORY_SCOPE_SYSTEM) == epoch) {
            ready = 1;
            break;
        }
        if ((unsigned long long)wall_clock64() - start >= max_ticks)
            break;
        __builtin_amdgcn_s_sleep(8);
    }
    stats[0] = epoch;
    stats[1] = polls;
    stats[2] = start;
    stats[3] = (unsigned long long)wall_clock64();
    stats[4] = ready;
    if (ready)
        *completed = epoch;
}

// Stream order keeps the game consumer behind the full copy. A missed epoch
// never reads the incoming backing. Read-only inputs retain their existing
// contents, while writable inputs get the last complete input snapshot.
extern "C" __global__ void copy_shared_input(
    unsigned int* flag, const unsigned int* completed, unsigned int epoch, const unsigned int* source,
    unsigned int* destination, unsigned int words, unsigned int* snapshot) {
    const unsigned int pixel = blockIdx.x * blockDim.x + threadIdx.x;
    if (*completed == epoch) {
        // Observe the same release on every workgroup that reads the external
        // buffer. Vulkan cannot update the flag again until HIP returns it.
        if (threadIdx.x == 0)
            (void)__hip_atomic_load(flag, __ATOMIC_ACQUIRE, __HIP_MEMORY_SCOPE_SYSTEM);
        __syncthreads();
        if (pixel >= words)
            return;
        __builtin_amdgcn_fence(__ATOMIC_ACQUIRE, "");
        const unsigned int word = source[pixel];
        destination[pixel] = word;
        if (snapshot)
            snapshot[pixel] = word;
    } else if (snapshot && pixel < words) {
        destination[pixel] = snapshot[pixel];
    }
}

// Runs after the game's producer is ordered on the chosen HIP stream. If the
// bounded input wait expired, keep the previous complete shared output.
extern "C" __global__ void publish_shared_output(
    const unsigned int* completed, unsigned int epoch,
    const unsigned int* source, unsigned int* shared_output, unsigned int words,
    unsigned int* revoked) {
    if (*completed != epoch)
        return;
    __shared__ unsigned int cancelled;
    if (threadIdx.x == 0)
        cancelled = __hip_atomic_load(revoked, __ATOMIC_ACQUIRE, __HIP_MEMORY_SCOPE_SYSTEM);
    __syncthreads();
    if (cancelled)
        return;
    const unsigned int pixel = blockIdx.x * blockDim.x + threadIdx.x;
    if (pixel < words)
        shared_output[pixel] = source[pixel];
}
