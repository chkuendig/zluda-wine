// SPDX-License-Identifier: MIT OR Apache-2.0
// One workgroup. Preserve the last valid CUDA input if the marker times out.
extern "C" __global__ void copy_bokeh_after_epoch(
    unsigned int* flag, unsigned int epoch, unsigned long long max_ticks,
    const unsigned int* source, unsigned int* destination, unsigned int* completed,
    unsigned int words, unsigned int* snapshot, unsigned long long* stats) {
    __shared__ unsigned int ready;
    const unsigned int thread = threadIdx.x;

    if (thread == 0) {
        ready = 0;
        const unsigned long long start = (unsigned long long)wall_clock64();
        unsigned int polls = 0;
        for (unsigned int i = 0; i < 200000; ++i) {
            ++polls;
            if (__hip_atomic_load(flag, __ATOMIC_ACQUIRE, __HIP_MEMORY_SCOPE_SYSTEM) == epoch) {
                ready = 1;
                break;
            }
            if ((unsigned long long)wall_clock64() - start >= max_ticks)
                break;
            __builtin_amdgcn_s_sleep(8);
        }
        if (stats) {
            stats[0] = epoch;
            stats[1] = polls;
            stats[2] = start;
            stats[3] = (unsigned long long)wall_clock64();
            stats[4] = ready;
        }
    }

    __syncthreads();
    if (!ready)
        return;
    __builtin_amdgcn_fence(__ATOMIC_ACQUIRE, "");
    for (unsigned int pixel = thread; pixel < words; pixel += blockDim.x) {
        const unsigned int word = source[pixel];
        destination[pixel] = word;
        if (snapshot)
            snapshot[pixel] = word;
    }
    __syncthreads();
    if (thread == 0)
        *completed = epoch;
}

// Runs behind the original game kernel in its legacy default stream. If the
// bounded input wait expired, keep the previous complete shared output.
extern "C" __global__ void publish_bokeh_epoch(
    const unsigned int* completed, unsigned int epoch,
    const unsigned int* source, unsigned int* shared_output, unsigned int words) {
    if (*completed != epoch)
        return;
    const unsigned int pixel = blockIdx.x * blockDim.x + threadIdx.x;
    if (pixel < words)
        shared_output[pixel] = source[pixel];
}
