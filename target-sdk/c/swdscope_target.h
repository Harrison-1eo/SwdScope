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
 *   // Optional: define SWDSCOPE_LOCK() / SWDSCOPE_UNLOCK() if called from multiple ISR priorities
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
 */
#ifndef SWDSCOPE_TARGET_H
#define SWDSCOPE_TARGET_H

#include <stddef.h>
#include <stdint.h>
#include <string.h>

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

#ifndef SWDSCOPE_RTT_CHANNEL
#define SWDSCOPE_RTT_CHANNEL 1u
#endif

#ifndef SWDSCOPE_RING_CAPACITY
#define SWDSCOPE_RING_CAPACITY 4096u /* Must be a power of 2 */
#endif

#ifndef SWDSCOPE_MAX_CHANNELS
#define SWDSCOPE_MAX_CHANNELS 8u
#endif

/* Trace event kinds matching swdscope-trace */
#define SWDSCOPE_TRACE_SLICE_BEGIN 1u
#define SWDSCOPE_TRACE_SLICE_END   2u
#define SWDSCOPE_TRACE_INSTANT     3u
#define SWDSCOPE_TRACE_COUNTER     4u

/* Memory ordering barriers preventing compiler/CPU reordering across ring head/tail */
#ifndef SWDSCOPE_MEM_BARRIER
#if defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L) && !defined(__STDC_NO_ATOMICS__)
#include <stdatomic.h>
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

extern uint16_t g_swdscope_seq;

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
#ifndef SWDSCOPE_WRITE_BYTES
#ifdef SWDSCOPE_USE_SEGGER_RTT
#include "SEGGER_RTT.h"
#define SWDSCOPE_WRITE_BYTES(ptr, len) \
    SEGGER_RTT_WriteNoLock(SWDSCOPE_RTT_CHANNEL, (ptr), (unsigned)(len))
#elif defined(SWDSCOPE_USE_INTERNAL_RING)
#if defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L)
_Static_assert((SWDSCOPE_RING_CAPACITY >= 64u) &&
               ((SWDSCOPE_RING_CAPACITY & (SWDSCOPE_RING_CAPACITY - 1u)) == 0u),
               "SWDSCOPE_RING_CAPACITY must be a power of 2 >= 64");
#endif

typedef struct {
    volatile uint32_t head;
    volatile uint32_t tail;
    uint32_t dropped;
    uint8_t buf[SWDSCOPE_RING_CAPACITY];
} swdscope_ring_t;

extern swdscope_ring_t g_swdscope_ring;

static inline size_t swdscope_ring_write(const uint8_t *src, size_t len) {
    uint32_t mask = SWDSCOPE_RING_CAPACITY - 1u;
    uint32_t head = g_swdscope_ring.head;
    uint32_t tail = g_swdscope_ring.tail;
    SWDSCOPE_MEM_BARRIER_ACQUIRE();
    uint32_t used = head - tail;
    if ((SWDSCOPE_RING_CAPACITY - used) < len) {
        g_swdscope_ring.dropped++;
        return 0u;
    }
    for (size_t i = 0; i < len; ++i) {
        g_swdscope_ring.buf[(head + (uint32_t)i) & mask] = src[i];
    }
    SWDSCOPE_MEM_BARRIER_RELEASE();
    g_swdscope_ring.head = head + (uint32_t)len;
    return len;
}

static inline size_t swdscope_ring_read(uint8_t *dst, size_t max_len) {
    uint32_t mask = SWDSCOPE_RING_CAPACITY - 1u;
    uint32_t head = g_swdscope_ring.head;
    SWDSCOPE_MEM_BARRIER_ACQUIRE();
    uint32_t tail = g_swdscope_ring.tail;
    uint32_t avail = head - tail;
    size_t n = (avail < max_len) ? (size_t)avail : max_len;
    for (size_t i = 0; i < n; ++i) {
        dst[i] = g_swdscope_ring.buf[(tail + (uint32_t)i) & mask];
    }
    SWDSCOPE_MEM_BARRIER_RELEASE();
    g_swdscope_ring.tail = tail + (uint32_t)n;
    return n;
}
#define SWDSCOPE_WRITE_BYTES(ptr, len) swdscope_ring_write((ptr), (len))
#define SWDSCOPE_INTERNAL_RING_IMPL 1
#endif
#endif

/*
 * Wire format (SWDSCOPE_PKT_SAMPLES):
 *   [0..2]  Magic 'S','W' (0x53, 0x57)
 *   [2]     Packet type (0x01)
 *   [3]     Channel count N (1..8)
 *   [4..6]  Sequence u16 LE
 *   [6..10] Hardware timestamp_us u32 LE
 *   [10..]  N * f32 LE channel samples
 *   [end-2] CRC-16/CCITT u16 LE over bytes [2 .. end-2]
 */
static inline void swdscope_note_drop(void) {
#ifdef SWDSCOPE_INTERNAL_RING_IMPL
    g_swdscope_ring.dropped++;
#endif
}

static inline size_t swdscope_capture_n(uint32_t timestamp_us,
                                        const float *values,
                                        size_t count) {
    if (count == 0u || count > SWDSCOPE_MAX_CHANNELS) {
        swdscope_note_drop();
        return 0u;
    }
    uint8_t frame[12u + (SWDSCOPE_MAX_CHANNELS * 4u)];
    size_t body_end = 10u + ((size_t)count * 4u);

    SWDSCOPE_LOCK();
    uint16_t seq = g_swdscope_seq++;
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
 */
static inline size_t swdscope_trace_event(uint32_t timestamp_us,
                                          uint16_t track_id,
                                          uint8_t event_kind,
                                          float value) {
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
uint16_t g_swdscope_seq = 0u;
#ifdef SWDSCOPE_INTERNAL_RING_IMPL
swdscope_ring_t g_swdscope_ring = {0};
#endif
#endif

#ifdef __cplusplus
}
#endif

#endif /* SWDSCOPE_TARGET_H */
