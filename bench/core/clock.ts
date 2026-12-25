// The host clock every timestamp in ADEMark uses: clock_gettime_nsec_np(CLOCK_UPTIME_RAW).
// The native helper reads the same clock (TESTS.md 1.1), so Bun and Swift timestamps are comparable.
// Linux (linux/README.md): CLOCK_MONOTONIC, which the Linux helper reads. Like the Mac's clock it stops during sleep.
import { dlopen, FFIType, ptr } from "bun:ffi";

const CLOCK_UPTIME_RAW = 8;
const LINUX_CLOCK_MONOTONIC = 1;

function macClock(): () => bigint {
  const libSystem = dlopen("/usr/lib/libSystem.B.dylib", {
    clock_gettime_nsec_np: { args: [FFIType.i32], returns: FFIType.u64 },
  });
  return () => libSystem.symbols.clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

function linuxClock(): () => bigint {
  const libc = dlopen("libc.so.6", {
    clock_gettime: { args: [FFIType.i32, FFIType.ptr], returns: FFIType.i32 },
  });
  const time = new BigInt64Array(2);
  const address = ptr(time);
  return () => {
    if (libc.symbols.clock_gettime(LINUX_CLOCK_MONOTONIC, address) !== 0) throw new Error("clock_gettime failed");
    return time[0]! * 1_000_000_000n + time[1]!;
  };
}

export const nowNs: () => bigint = process.platform === "linux" ? linuxClock() : macClock();
