// SPDX-License-Identifier: MIT OR Apache-2.0
// Execute the unchanged HIP gate functions for a single simulated work item.
// This fixture checks exact data and timeout branches, without modelling GPU
// scope, execution concurrency, or Vulkan/HIP cache coherency.
#include <cassert>

#define __global__
#define __shared__ static
#define __HIP_MEMORY_SCOPE_SYSTEM 0
#define __hip_atomic_load(ptr, order, scope) __atomic_load_n(ptr, order)
#define __builtin_amdgcn_s_sleep(cycles) (void)(cycles)
#define __builtin_amdgcn_fence(order, scope) (void)(order)
#define __syncthreads() (void)0

static struct { unsigned x; } blockIdx{0}, blockDim{1}, threadIdx{0};
static unsigned long long tick = 0;
static unsigned long long wall_clock64() { return tick++; }
#include "../src/graphics_gate.hip"

int main() {
    unsigned flag = 1, complete = 0, input = 0xab12cd34, scratch = 0, snapshot = 0;
    unsigned output = 0, revoked = 0;
    unsigned long long stats[5] = {};
    poll_shared_input(&flag, 1, 250, &complete, stats);
    assert(complete == 1 && stats[4] == 1);
    copy_shared_input(&flag, &complete, 1, &input, &scratch, 1, &snapshot);
    assert(scratch == input && snapshot == input);
    publish_shared_output(&complete, 1, &scratch, &output, 1, &revoked);
    assert(output == input);

    unsigned previous = input;
    input = 0x11223344;
    scratch = 0x55667788;
    flag = 3; // A wrong/newer marker is a miss as well.
    poll_shared_input(&flag, 2, 250, &complete, stats);
    assert(complete == 1 && stats[4] == 0 && stats[3] - stats[2] == 251);
    copy_shared_input(&flag, &complete, 2, &input, &scratch, 1, &snapshot);
    assert(scratch == previous && snapshot == previous);
    scratch = 0x55667788;
    copy_shared_input(&flag, &complete, 2, &input, &scratch, 1, nullptr);
    assert(scratch == 0x55667788);
    publish_shared_output(&complete, 2, &scratch, &output, 1, &revoked);
    assert(output == previous);

    poll_shared_input(&flag, 3, 250, &complete, stats);
    copy_shared_input(&flag, &complete, 3, &input, &scratch, 1, &snapshot);
    assert(scratch == input && snapshot == input);
    revoked = 1;
    publish_shared_output(&complete, 3, &scratch, &output, 1, &revoked);
    assert(output == previous);
}
