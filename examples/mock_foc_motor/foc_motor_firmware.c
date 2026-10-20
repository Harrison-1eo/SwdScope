/*
 * Example Cortex-M4 FOC Motor Control Firmware Symbols for SwdScope
 * Demonstrates structs, nested arrays, PID tuning structs, bitfields,
 * enums, const calibration tables, file-local statics, and large buffers.
 */
#include <stdbool.h>
#include <stdint.h>

typedef enum {
    MOTOR_IDLE = 0,
    MOTOR_ALIGN = 1,
    MOTOR_CLOSED_LOOP = 2,
    MOTOR_FAULT = 3
} MotorState;

typedef struct {
    uint32_t pwm_enabled : 1;
    uint32_t hall_ok     : 1;
    uint32_t overcurrent : 1;
    uint32_t overvoltage : 1;
    uint32_t fault_code  : 4;
    int32_t  trim_offset : 5;
    uint32_t reserved    : 19;
} MotorStatusFlags;

typedef struct {
    volatile float kp;
    volatile float ki;
    volatile float kd;
    float integral;
    float prev_error;
} PidController;

typedef struct {
    float i_q;
    float i_d;
    float target_iq;
    float v_bus;
    float angle_rad;
    float rpm;
    uint32_t pwm_tick;
} FocAxis;

typedef struct {
    FocAxis foc[2];
    PidController id_pid;
    PidController iq_pid;
    MotorState state;
    MotorStatusFlags flags;
    bool enable_step_test;
    uint8_t rx_buf[4096];
} MotorControlBlock;

/* Placed in SRAM (0x2000_0000+) */
MotorControlBlock g_motor_ctrl = {
    .foc = {
        { .i_q = 0.0f, .i_d = 0.0f, .target_iq = 2.5f, .v_bus = 24.0f, .angle_rad = 0.0f, .rpm = 1200.0f, .pwm_tick = 0 },
        { .i_q = 0.0f, .i_d = 0.0f, .target_iq = 0.0f, .v_bus = 24.0f, .angle_rad = 0.0f, .rpm = 0.0f, .pwm_tick = 0 }
    },
    .id_pid = { .kp = 0.85f, .ki = 12.0f, .kd = 0.02f, .integral = 0.0f, .prev_error = 0.0f },
    .iq_pid = { .kp = 1.20f, .ki = 18.0f, .kd = 0.015f, .integral = 0.0f, .prev_error = 0.0f },
    .state = MOTOR_CLOSED_LOOP,
    .flags = { .pwm_enabled = 1, .hall_ok = 1, .overcurrent = 0, .overvoltage = 0, .fault_code = 0, .trim_offset = -3, .reserved = 0 },
    .enable_step_test = true,
    .rx_buf = { 0 }
};

/* File-local static variable */
static uint32_t s_isr_counter = 100;

/* Read-only constant placed in Flash (.rodata, 0x0800_0000+) */
const float g_max_current_limit = 15.0f;

void Reset_Handler(void) {
    s_isr_counter++;
    g_motor_ctrl.foc[0].pwm_tick = s_isr_counter;
    g_motor_ctrl.foc[0].i_q += g_max_current_limit * 0.0f;
}
