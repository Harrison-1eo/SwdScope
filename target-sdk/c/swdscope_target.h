/*
 * SwdScope Target High-Speed Capture SDK (Single-Header C99/C11)
 * License: MIT OR Apache-2.0
 *
 * Designed for 20kHz~50kHz PWM/FOC ISR & DSP telemetry capture over SEGGER RTT
 * Up-Channel 1 (or any custom byte sink), bypassing SWD polling jitter.
 *
 * Quick start:
 *   #define SWDSCOPE_IMPLEMENTATION
 *   #define SWDSCOPE_USE_SEGGER_RTT   // REQUIRED transport (or define SWDSCOPE_WRITE_BYTES)
 *   // If firmware (C99 or C11) calls from more than one execution context,
 *   // define SWDSCOPE_LOCK() / SWDSCOPE_UNLOCK() as a real critical section.
 *   // The atomic sequence counter alone prevents a data race, but does not
 *   // preserve allocation-to-wire ordering across contexts.
 *   #include "swdscope_target.h"
 *
 * SEGGER RTT setup (once at startup):
 *   static uint8_t rtt_up1[8192];
 *   SEGGER_RTT_Init();
 *   SEGGER_RTT_ConfigUpBuffer(SWDSCOPE_RTT_CHANNEL, "SwdScope", rtt_up1,
 *                             sizeof(rtt_up1), SEGGER_RTT_MODE_NO_BLOCK_SKIP);
 *
 * Use SEGGER_RTT_MODE_NO_BLOCK_SKIP (not TRIM): the SDK drops an entire frame when the
 * RTT buffer is temporarily full instead of leaving a truncated frame on the wire.
 * The internal 4KB ring is only for offline tests and never reaches the host by itself:
 * if you use it, drain `g_swdscope_ring` over SWD/RTT yourself. Define
 * SWDSCOPE_USE_INTERNAL_RING explicitly for that case (or for unit tests).
 *
 *   // Inside 20kHz PWM ISR:
 *   SWDSCOPE_CAPTURE(dwt_micros(), i_a, i_b, angle_rad);
 *
 *   // Optional, once at startup (outside the ISR): register human-readable
 *   // names for trace tracks. Events emitted afterwards use the registered
 *   // name for both track_name and name; unregistered tracks keep the
 *   // legacy Track_N / Event_N names.
 *   SWDSCOPE_REGISTER_TRACK(1u, "motor_iq");
 */
#ifndef SWDSCOPE_TARGET_H
#define SWDSCOPE_TARGET_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>
#ifdef __cplusplus
#include <type_traits>
#endif

#if !defined(SWDSCOPE_WRITE_BYTES) && !defined(SWDSCOPE_USE_SEGGER_RTT) && \
    !defined(SWDSCOPE_USE_INTERNAL_RING)
#error "SwdScope SDK needs a transport: define SWDSCOPE_USE_SEGGER_RTT (configure RTT Up-Channel 1 first), or define SWDSCOPE_WRITE_BYTES(ptr,len). For offline unit tests define SWDSCOPE_USE_INTERNAL_RING."
#endif

#ifdef __cplusplus
extern "C" {
#endif

#define SWDSCOPE_MAGIC_0 0x53u /* 'S' */
#define SWDSCOPE_MAGIC_1 0x57u /* 'W' */
#define SWDSCOPE_PKT_SAMPLES 0x01u
#define SWDSCOPE_PKT_TRACE   0x02u
#define SWDSCOPE_PKT_TRACE_META 0x03u

#ifndef SWDSCOPE_RTT_CHANNEL
#define SWDSCOPE_RTT_CHANNEL 1u
#endif

#ifndef SWDSCOPE_RING_CAPACITY
#define SWDSCOPE_RING_CAPACITY 4096u /* Must be a power of 2 */
#endif

#ifndef SWDSCOPE_MAX_CHANNELS
#define SWDSCOPE_MAX_CHANNELS 8u
#endif

#if (SWDSCOPE_MAX_CHANNELS < 1u) || (SWDSCOPE_MAX_CHANNELS > 255u)
#error "SWDSCOPE_MAX_CHANNELS must be within 1..255 (the wire count is one byte)"
#endif

/* Maximum UTF-8 byte length of a trace track name registered with
 * SWDSCOPE_REGISTER_TRACK(). Keep in sync with the host decoder's limit. */
#ifndef SWDSCOPE_MAX_TRACK_NAME_LEN
#define SWDSCOPE_MAX_TRACK_NAME_LEN 64u
#endif

#if (SWDSCOPE_MAX_TRACK_NAME_LEN < 1u) || (SWDSCOPE_MAX_TRACK_NAME_LEN > 64u)
#error "SWDSCOPE_MAX_TRACK_NAME_LEN must be within 1..64 (host decoder limit)"
#endif

#ifdef SWDSCOPE_USE_SEGGER_RTT
#if SWDSCOPE_RTT_CHANNEL != 1u
#error "SwdScope reads SEGGER RTT Up-Channel 1; keep SWDSCOPE_RTT_CHANNEL at 1"
#endif
#endif

/* Trace event kinds matching swdscope-trace */
#define SWDSCOPE_TRACE_SLICE_BEGIN 1u
#define SWDSCOPE_TRACE_SLICE_END   2u
#define SWDSCOPE_TRACE_INSTANT     3u
#define SWDSCOPE_TRACE_COUNTER     4u

/* Memory ordering barriers preventing compiler/CPU reordering across ring head/tail */
#if defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L) && !defined(__STDC_NO_ATOMICS__)
#include <stdatomic.h>
#define SWDSCOPE_HAS_C11_ATOMICS 1
#endif

#ifndef SWDSCOPE_MEM_BARRIER
#if defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L) && !defined(__STDC_NO_ATOMICS__)
#define SWDSCOPE_MEM_BARRIER_RELEASE() atomic_thread_fence(memory_order_release)
#define SWDSCOPE_MEM_BARRIER_ACQUIRE() atomic_thread_fence(memory_order_acquire)
#elif defined(__GNUC__) || defined(__clang__)
#define SWDSCOPE_MEM_BARRIER_RELEASE() __sync_synchronize()
#define SWDSCOPE_MEM_BARRIER_ACQUIRE() __sync_synchronize()
#else
#define SWDSCOPE_MEM_BARRIER_RELEASE() do {} while (0)
#define SWDSCOPE_MEM_BARRIER_ACQUIRE() do {} while (0)
#endif
#else
#define SWDSCOPE_MEM_BARRIER_RELEASE() SWDSCOPE_MEM_BARRIER()
#define SWDSCOPE_MEM_BARRIER_ACQUIRE() SWDSCOPE_MEM_BARRIER()
#endif

/* Override SWDSCOPE_LOCK() / SWDSCOPE_UNLOCK() if invoking from nested ISR priorities */
#ifndef SWDSCOPE_LOCK
#define SWDSCOPE_LOCK()   do {} while (0)
#define SWDSCOPE_UNLOCK() do {} while (0)
#endif

#if defined(SWDSCOPE_HAS_C11_ATOMICS)
extern _Atomic uint16_t g_swdscope_seq;
#else
extern uint16_t g_swdscope_seq;
#endif

/* Fast 16-entry nibble-table CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF) */
static inline uint16_t swdscope_crc16_ccitt(const uint8_t *data, size_t len) {
    static const uint16_t tbl[16] = {
        0x0000u, 0x1021u, 0x2042u, 0x3063u, 0x4084u, 0x50A5u, 0x60C6u, 0x70E7u,
        0x8108u, 0x9129u, 0xA14Au, 0xB16Bu, 0xC18Cu, 0xD1ADu, 0xE1CEu, 0xF1EFu
    };
    uint16_t crc = 0xFFFFu;
    for (size_t i = 0; i < len; ++i) {
        uint8_t b = data[i];
        crc = (uint16_t)((crc << 4) ^ tbl[((crc >> 12) ^ (b >> 4)) & 0x0Fu]);
        crc = (uint16_t)((crc << 4) ^ tbl[((crc >> 12) ^ (b & 0x0Fu)) & 0x0Fu]);
    }
    return crc;
}

static inline void swdscope_put_u16_le(uint8_t *dst, uint16_t v) {
    dst[0] = (uint8_t)(v & 0xFFu);
    dst[1] = (uint8_t)((v >> 8) & 0xFFu);
}

static inline void swdscope_put_u32_le(uint8_t *dst, uint32_t v) {
    dst[0] = (uint8_t)(v & 0xFFu);
    dst[1] = (uint8_t)((v >> 8) & 0xFFu);
    dst[2] = (uint8_t)((v >> 16) & 0xFFu);
    dst[3] = (uint8_t)((v >> 24) & 0xFFu);
}

static inline void swdscope_put_f32_le(uint8_t *dst, float v) {
    uint32_t bits = 0;
    memcpy(&bits, &v, sizeof(bits));
    swdscope_put_u32_le(dst, bits);
}

/* Transport selection: SEGGER RTT, custom SWDSCOPE_WRITE_BYTES, or explicit offline ring. */
/*
 * A custom SWDSCOPE_WRITE_BYTES(ptr, len) sink MUST return the number of
 * bytes actually written, as a value convertible to size_t (the SEGGER RTT
 * example returns an unsigned int). All-or-nothing frame semantics are
 * assumed: a short return is treated as a dropped frame, not retried. A void
 * sink function is not a compatible return type. A `bool`/`_Bool` sink is
 * rejected at compile time where the language/toolchain supports detection
 * (C11 _Generic, GNU C __typeof__, and C++11 type_traits): returning true (1)
 * after writing a frame would otherwise be misread as a one-byte short write
 * and report 0 even though the whole frame reached the wire. C99 compilers
 * without the GNU typeof extension, and an `int` sink that semantically
 * returns only 0/1, cannot be diagnosed portably: such a sink is unsupported
 * and must be changed to return the actual byte count (for example
 * `(size_t)written`). The size_t-returning default/internal-ring sinks and
 * C++ builds remain accepted.
 */
#ifndef SWDSCOPE_WRITE_BYTES
#ifdef SWDSCOPE_USE_SEGGER_RTT
#include "SEGGER_RTT.h"
#define SWDSCOPE_WRITE_BYTES(ptr, len) \
    SEGGER_RTT_Write(SWDSCOPE_RTT_CHANNEL, (ptr), (unsigned)(len))
#elif defined(SWDSCOPE_USE_INTERNAL_RING)
#if defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L)
_Static_assert((SWDSCOPE_RING_CAPACITY >= 64u) &&
               ((SWDSCOPE_RING_CAPACITY & (SWDSCOPE_RING_CAPACITY - 1u)) == 0u),
               "SWDSCOPE_RING_CAPACITY must be a power of 2 >= 64");
#else
/* C99/C++ pre-C11 fallback compile-time check (negative array size on error). */
typedef char swdscope_static_assert_ring_capacity[
    ((SWDSCOPE_RING_CAPACITY >= 64u) &&
     ((SWDSCOPE_RING_CAPACITY & (SWDSCOPE_RING_CAPACITY - 1u)) == 0u))
        ? 1
        : -1
];
#endif

#if defined(SWDSCOPE_HAS_C11_ATOMICS)
/* C11: head/tail are real atomic objects. Release/acquire fences below pair
 * with relaxed atomic stores/loads so the ring buffer is free of C11 data
 * races when the producer (ISR) and the draining context run concurrently. */
typedef _Atomic uint32_t swdscope_ring_pos_t;
typedef _Atomic uint32_t swdscope_ring_count_t;
static inline uint32_t swdscope_ring_pos_load(const swdscope_ring_pos_t *pos) {
    return atomic_load_explicit(pos, memory_order_relaxed);
}
static inline void swdscope_ring_pos_store(swdscope_ring_pos_t *pos, uint32_t value) {
    atomic_store_explicit(pos, value, memory_order_relaxed);
}
#else
/* C99 fallback: keep the historical volatile + compiler/CPU fence behavior. */
typedef volatile uint32_t swdscope_ring_pos_t;
typedef uint32_t swdscope_ring_count_t;
static inline uint32_t swdscope_ring_pos_load(const swdscope_ring_pos_t *pos) {
    return *pos;
}
static inline void swdscope_ring_pos_store(swdscope_ring_pos_t *pos, uint32_t value) {
    *pos = value;
}
#endif

typedef struct {
    swdscope_ring_pos_t head;
    swdscope_ring_pos_t tail;
    swdscope_ring_count_t dropped;
    uint8_t buf[SWDSCOPE_RING_CAPACITY];
} swdscope_ring_t;

extern swdscope_ring_t g_swdscope_ring;

static inline void swdscope_ring_note_drop(void) {
#if defined(SWDSCOPE_HAS_C11_ATOMICS)
    atomic_fetch_add_explicit(&g_swdscope_ring.dropped, 1u, memory_order_relaxed);
#else
    g_swdscope_ring.dropped++;
#endif
}

static inline size_t swdscope_ring_write(const uint8_t *src, size_t len) {
    uint32_t mask = SWDSCOPE_RING_CAPACITY - 1u;
    uint32_t head = swdscope_ring_pos_load(&g_swdscope_ring.head);
    uint32_t tail = swdscope_ring_pos_load(&g_swdscope_ring.tail);
    SWDSCOPE_MEM_BARRIER_ACQUIRE();
    uint32_t used = head - tail;
    if ((SWDSCOPE_RING_CAPACITY - used) < len) {
        swdscope_ring_note_drop();
        return 0u;
    }
    for (size_t i = 0; i < len; ++i) {
        g_swdscope_ring.buf[(head + (uint32_t)i) & mask] = src[i];
    }
    SWDSCOPE_MEM_BARRIER_RELEASE();
    swdscope_ring_pos_store(&g_swdscope_ring.head, head + (uint32_t)len);
    return len;
}

static inline size_t swdscope_ring_read(uint8_t *dst, size_t max_len) {
    uint32_t mask = SWDSCOPE_RING_CAPACITY - 1u;
    uint32_t head = swdscope_ring_pos_load(&g_swdscope_ring.head);
    SWDSCOPE_MEM_BARRIER_ACQUIRE();
    uint32_t tail = swdscope_ring_pos_load(&g_swdscope_ring.tail);
    uint32_t avail = head - tail;
    size_t n = (avail < max_len) ? (size_t)avail : max_len;
    for (size_t i = 0; i < n; ++i) {
        dst[i] = g_swdscope_ring.buf[(tail + (uint32_t)i) & mask];
    }
    SWDSCOPE_MEM_BARRIER_RELEASE();
    swdscope_ring_pos_store(&g_swdscope_ring.tail, tail + (uint32_t)n);
    return n;
}
#define SWDSCOPE_WRITE_BYTES(ptr, len) swdscope_ring_write((ptr), (len))
#define SWDSCOPE_INTERNAL_RING_IMPL 1
#endif
#endif

/*
 * Compile-time rejection of bool-returning custom sinks. The sink call is in
 * an unevaluated context, so it has no side effects.
 */
#if defined(SWDSCOPE_WRITE_BYTES)
#if defined(__cplusplus)
static_assert(
    !std::is_same<decltype(SWDSCOPE_WRITE_BYTES((const uint8_t *)0, (size_t)0)), bool>::value,
    "SwdScope: SWDSCOPE_WRITE_BYTES must return the number of bytes written (convertible to size_t), not bool");
#elif defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L)
_Static_assert(
    !_Generic(SWDSCOPE_WRITE_BYTES((const uint8_t *)0, (size_t)0), _Bool: 1, default: 0),
    "SwdScope: SWDSCOPE_WRITE_BYTES must return the number of bytes written (convertible to size_t), not bool");
#elif defined(__GNUC__) || defined(__clang__)
typedef char swdscope_sink_must_not_return_bool[
    __builtin_types_compatible_p(
        __typeof__(SWDSCOPE_WRITE_BYTES((const uint8_t *)0, (size_t)0)), _Bool)
        ? -1
        : 1
];
#endif
#endif

/*
 * Wire format (SWDSCOPE_PKT_SAMPLES):
 *   [0..2]  Magic 'S','W' (0x53, 0x57)
 *   [2]     Packet type (0x01)
 *   [3]     Channel count N (1..SWDSCOPE_MAX_CHANNELS, max 255 on wire)
 *   [4..6]  Sequence u16 LE
 *   [6..10] Hardware timestamp_us u32 LE
 *   [10..]  N * f32 LE channel samples
 *   [end-2] CRC-16/CCITT u16 LE over bytes [2 .. end-2]
 */
static inline void swdscope_note_drop(void) {
#ifdef SWDSCOPE_INTERNAL_RING_IMPL
    swdscope_ring_note_drop();
#endif
}

static inline size_t swdscope_capture_n(uint32_t timestamp_us,
                                        const float *values,
                                        size_t count) {
    if (count == 0u || count > SWDSCOPE_MAX_CHANNELS) {
        SWDSCOPE_LOCK();
        swdscope_note_drop();
        SWDSCOPE_UNLOCK();
        return 0u;
    }
    uint8_t frame[12u + (SWDSCOPE_MAX_CHANNELS * 4u)];
    size_t body_end = 10u + ((size_t)count * 4u);

    SWDSCOPE_LOCK();
    if (values == NULL) {
        swdscope_note_drop();
        SWDSCOPE_UNLOCK();
        return 0u;
    }
#if defined(SWDSCOPE_HAS_C11_ATOMICS)
    uint16_t seq = atomic_fetch_add_explicit(&g_swdscope_seq, 1u, memory_order_relaxed);
#else
    uint16_t seq = g_swdscope_seq++;
#endif
    frame[0] = SWDSCOPE_MAGIC_0;
    frame[1] = SWDSCOPE_MAGIC_1;
    frame[2] = SWDSCOPE_PKT_SAMPLES;
    frame[3] = (uint8_t)count;
    swdscope_put_u16_le(&frame[4], seq);
    swdscope_put_u32_le(&frame[6], timestamp_us);
    for (uint8_t i = 0; i < count; ++i) {
        swdscope_put_f32_le(&frame[10u + ((size_t)i * 4u)], values[i]);
    }
    uint16_t crc = swdscope_crc16_ccitt(&frame[2], body_end - 2u);
    swdscope_put_u16_le(&frame[body_end], crc);
    size_t written = (size_t)SWDSCOPE_WRITE_BYTES(frame, body_end + 2u);
    SWDSCOPE_UNLOCK();
    return (written == body_end + 2u) ? written : 0u;
}

/*
 * Wire format (SWDSCOPE_PKT_TRACE):
 *   [0..2]   Magic 'S','W'
 *   [2]      Packet type (0x02)
 *   [3]      Event kind (1=Begin, 2=End, 3=Instant, 4=Counter)
 *   [4..6]   Track ID u16 LE
 *   [6..10]  Hardware timestamp_us u32 LE
 *   [10..14] Value f32 LE (or event arg)
 *   [14..16] CRC-16/CCITT u16 LE over bytes [2..14]
 *
 * Wire format (SWDSCOPE_PKT_TRACE_META, optional and backwards compatible):
 *   [0..2]      Magic 'S','W'
 *   [2]         Packet type (0x03)
 *   [3]         Name length N in bytes (1..SWDSCOPE_MAX_TRACK_NAME_LEN)
 *   [4..6]      Track ID u16 LE
 *   [6..6+N]    Track name, N UTF-8 bytes without a NUL terminator
 *   [6+N..8+N]  CRC-16/CCITT u16 LE over bytes [2..6+N]
 *
 * Metadata is optional: emit it once at startup before trace events. The host
 * validates the length/UTF-8/CRC and maps track_id to the registered name for
 * subsequent trace events. Without metadata the host keeps Track_N / Event_N.
 */
static inline size_t swdscope_trace_event(uint32_t timestamp_us,
                                          uint16_t track_id,
                                          uint8_t event_kind,
                                          float value) {
    if (event_kind < SWDSCOPE_TRACE_SLICE_BEGIN ||
        event_kind > SWDSCOPE_TRACE_COUNTER) {
        return 0u;
    }
    uint8_t frame[16];
    frame[0] = SWDSCOPE_MAGIC_0;
    frame[1] = SWDSCOPE_MAGIC_1;
    frame[2] = SWDSCOPE_PKT_TRACE;
    frame[3] = event_kind;
    swdscope_put_u16_le(&frame[4], track_id);
    swdscope_put_u32_le(&frame[6], timestamp_us);
    swdscope_put_f32_le(&frame[10], value);
    uint16_t crc = swdscope_crc16_ccitt(&frame[2], 12u);
    swdscope_put_u16_le(&frame[14], crc);
    SWDSCOPE_LOCK();
    size_t written = (size_t)SWDSCOPE_WRITE_BYTES(frame, sizeof(frame));
    SWDSCOPE_UNLOCK();
    return (written == sizeof(frame)) ? written : 0u;
}

/*
 * Registers a display name for a trace track (optional; call once at startup,
 * not from the ISR). `name` must point to valid UTF-8 without embedded NULs;
 * its length must be within 1..SWDSCOPE_MAX_TRACK_NAME_LEN bytes.
 * Returns the number of wire bytes written, or 0 on invalid input / dropped frame.
 */
static inline size_t swdscope_trace_register(uint16_t track_id, const char *name) {
    if (name == NULL) {
        return 0u;
    }
    size_t len = 0u;
    while (len <= SWDSCOPE_MAX_TRACK_NAME_LEN && name[len] != '\0') {
        ++len;
    }
    if (len == 0u || len > SWDSCOPE_MAX_TRACK_NAME_LEN) {
        return 0u;
    }
    uint8_t frame[8u + SWDSCOPE_MAX_TRACK_NAME_LEN];
    size_t body_end = 6u + len;
    frame[0] = SWDSCOPE_MAGIC_0;
    frame[1] = SWDSCOPE_MAGIC_1;
    frame[2] = SWDSCOPE_PKT_TRACE_META;
    frame[3] = (uint8_t)len;
    swdscope_put_u16_le(&frame[4], track_id);
    memcpy(&frame[6], name, len);
    uint16_t crc = swdscope_crc16_ccitt(&frame[2], 4u + len);
    swdscope_put_u16_le(&frame[body_end], crc);
    size_t total_len = body_end + 2u;
    SWDSCOPE_LOCK();
    size_t written = SWDSCOPE_WRITE_BYTES(frame, total_len);
    SWDSCOPE_UNLOCK();
    return (written == total_len) ? written : 0u;
}

#define SWDSCOPE_REGISTER_TRACK(track_id, name) \
    ((void)swdscope_trace_register((uint16_t)(track_id), (name)))

#define SWDSCOPE_CAPTURE(ts_us, ...)                                             \
    do {                                                                         \
        const float _swds_vals[] = {__VA_ARGS__};                                \
        (void)swdscope_capture_n((uint32_t)(ts_us),                              \
                                 _swds_vals,                                     \
                                 sizeof(_swds_vals) / sizeof(float));            \
    } while (0)

#define SWDSCOPE_TRACE_BEGIN(ts_us, track_id) \
    (void)swdscope_trace_event((uint32_t)(ts_us), (uint16_t)(track_id), SWDSCOPE_TRACE_SLICE_BEGIN, 0.0f)

#define SWDSCOPE_TRACE_END(ts_us, track_id) \
    (void)swdscope_trace_event((uint32_t)(ts_us), (uint16_t)(track_id), SWDSCOPE_TRACE_SLICE_END, 0.0f)

#ifdef SWDSCOPE_IMPLEMENTATION
#if defined(SWDSCOPE_HAS_C11_ATOMICS)
_Atomic uint16_t g_swdscope_seq = 0u;
#else
uint16_t g_swdscope_seq = 0u;
#endif
#ifdef SWDSCOPE_INTERNAL_RING_IMPL
#ifdef __cplusplus
swdscope_ring_t g_swdscope_ring = {};
#else
swdscope_ring_t g_swdscope_ring = {0};
#endif
#endif
#endif

#ifdef __cplusplus
}
#endif

#endif /* SWDSCOPE_TARGET_H */
