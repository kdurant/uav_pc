<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { AppConfig, MotorState } from "../../types";
import { useToast } from "../../composables/useToast";

const props = defineProps<{
  connected: boolean;
  deviceIp?: string;
}>();

const toast = useToast();

/** 命令动作 → 中文提示名，用于失败通知 */
const MOTOR_ACTION_LABELS: Record<string, string> = {
  init: "初始化",
  run: "启动",
  stop: "停止",
  move_to: "移动到目标位置",
  home: "开始回零",
  home_stop: "停止回零",
  read: "读取状态",
};

// ===== 电机控制（0x0f00 透传） =====
const motorBusy = ref(false);
const motorState = ref<MotorState | null>(null);
const motorSpeed = ref(100); // rpm
const motorTargetPos = ref(0);
/** 回零方法固定使用驱动器默认配置 */
const MOTOR_HOME_METHOD = 34;

/** 从配置初始化转速，设备专用配置应用后同步刷新 */
function applyMotorDefaults(cfg: AppConfig) {
  motorSpeed.value = cfg.motor.speed_rpm;
}

let unlistenConfig: (() => void) | null = null;

onMounted(async () => {
  try {
    applyMotorDefaults(await invoke<AppConfig>("get_app_config"));
  } catch (e) {
    console.error("get_app_config failed:", e);
  }
  unlistenConfig = await listen<AppConfig>("device-config-applied", (event) => {
    applyMotorDefaults(event.payload);
  });
  unlistenCycle = await listen<number[]>("motor-cycle-status", (event) => {
    const data = event.payload;
    if (!Array.isArray(data) || data.length < 3) return;
    cycleStatus.value = { event: data[0], wavelength: data[1], bitmap: data[2] };
    // event=3：回零失败，设备端循环已终止
    if (data[0] === 3) cycleEnabled.value = false;
  });
});

onUnmounted(() => {
  unlistenConfig?.();
  unlistenConfig = null;
  unlistenCycle?.();
  unlistenCycle = null;
});

async function motorAction(action: string, value?: number): Promise<boolean> {
  if (!props.connected || !props.deviceIp) return false;
  if (cycleEnabled.value) {
    toast.warning("波长循环运行中", "请先停止循环后再使用手动电机控制");
    return false;
  }
  motorBusy.value = true;
  try {
    const state = await invoke<MotorState | null>("motor_command", {
      deviceIp: props.deviceIp,
      action,
      value,
    });
    if (state) motorState.value = state;
    return true;
  } catch (e) {
    console.error(`motor_command ${action} failed:`, e);
    toast.error(
      `电机${MOTOR_ACTION_LABELS[action] ?? action}失败`,
      String(e)
    );
    return false;
  } finally {
    motorBusy.value = false;
  }
}

async function initMotor() {
  await motorAction("init");
}

async function runMotor() {
  await motorAction("run", Math.trunc(motorSpeed.value));
}

async function stopMotor() {
  await motorAction("stop");
}

async function moveMotor() {
  await motorAction("move_to", Math.trunc(motorTargetPos.value));
}

async function homeMotor() {
  await motorAction("home", MOTOR_HOME_METHOD);
}

async function stopHoming() {
  await motorAction("home_stop");
}

async function refreshMotorState() {
  await motorAction("read");
}

// ===== 0x0efe 波长循环控制 =====
interface CycleTarget {
  /** XRT（位置电机）目标位置 */
  xrt: number;
  /** EPOS2（滤光片电机）目标位置 */
  epos2: number;
}

const cycleTargets = ref<CycleTarget[]>(
  Array.from({ length: 5 }, () => ({ xrt: 0, epos2: 0 }))
);
const cycleInterval = ref(5);
const cycleEnabled = ref(false);
const cycleBusy = ref(false);
const cycleStatus = ref<{ event: number; wavelength: number; bitmap: number } | null>(
  null
);
let unlistenCycle: (() => void) | null = null;

/** 设备上报的循环异常状态文本 */
const cycleStatusText = computed(() => {
  const st = cycleStatus.value;
  if (!st) return "";
  if (st.event === 3) {
    const axis =
      st.bitmap === 0b01 ? "XRT" : st.bitmap === 0b10 ? "EPOS2" : "XRT / EPOS2";
    return `回零失败（${axis}），循环已终止`;
  }
  if (st.event === 1) {
    const axes: string[] = [];
    if (st.bitmap & 0b01) axes.push("XRT");
    if (st.bitmap & 0b10) axes.push("EPOS2");
    return `波长 ${st.wavelength} 未到位：${axes.join(" / ") || "未知轴"}`;
  }
  return `循环状态事件 ${st.event}，波长 ${st.wavelength}，位图 0b${st.bitmap
    .toString(2)
    .padStart(2, "0")}`;
});
const cycleStatusWarn = computed(
  () => !!cycleStatus.value && (cycleStatus.value.event === 1 || cycleStatus.value.event === 3)
);

async function setMotorCycle(enable: boolean) {
  if (!props.connected || !props.deviceIp) {
    toast.warning("请先连接设备", "波长循环需要设备在线");
    return;
  }
  cycleBusy.value = true;
  try {
    await invoke("motor_cycle_command", {
      deviceIp: props.deviceIp,
      enable,
      intervalS: Math.trunc(Number(cycleInterval.value) || 5),
      targets: cycleTargets.value.map((t) => ({
        xrt: Math.trunc(Number(t.xrt) || 0),
        epos2: Math.max(0, Math.trunc(Number(t.epos2) || 0)),
      })),
    });
    cycleEnabled.value = enable;
    if (enable) cycleStatus.value = null;
    toast.success(
      enable ? "已启动波长循环" : "已停止波长循环",
      enable ? "设备将先回零，再按波长 1~5 循环切换" : undefined
    );
  } catch (e) {
    toast.error(enable ? "启动波长循环失败" : "停止波长循环失败", String(e));
  } finally {
    cycleBusy.value = false;
  }
}

/** 断开连接时清空设备读数 */
watch(
  () => props.connected,
  (connected) => {
    if (!connected) {
      motorState.value = null;
      cycleEnabled.value = false;
      cycleStatus.value = null;
    }
  }
);
</script>

<template>
  <div class="tab-content">
    <section class="ctrl-group">
      <h4 class="group-title">电机状态</h4>
      <div class="feedback-list">
        <div class="feedback-row">
          <span class="feedback-name">实际位置</span>
          <span class="feedback-val">{{ motorState ? motorState.position : "-" }}</span>
        </div>
        <div class="feedback-row">
          <span class="feedback-name">实际速度</span>
          <span class="feedback-val">{{ motorState ? motorState.velocity + " rpm" : "-" }}</span>
        </div>
      </div>
      <button class="block" :disabled="motorBusy" @click="refreshMotorState">
        {{ motorBusy ? "读取中..." : "刷新状态" }}
      </button>
    </section>

    <section class="ctrl-group">
      <h4 class="group-title">驱动器</h4>
      <button class="accent block" :disabled="motorBusy" @click="initMotor">
        {{ motorBusy ? "执行中..." : "初始化驱动器" }}
      </button>
    </section>

    <section class="ctrl-group">
      <h4 class="group-title">速度模式</h4>
      <div class="field-list">
        <label class="field">
          <span class="field-label">目标转速 (rpm)</span>
          <input type="number" v-model.number="motorSpeed" min="0" max="3571" />
        </label>
      </div>
      <div class="btn-row">
        <button class="accent" :disabled="motorBusy" @click="runMotor">运行</button>
        <button :disabled="motorBusy" @click="stopMotor">停止</button>
      </div>
    </section>

    <section class="ctrl-group">
      <h4 class="group-title">电机归零</h4>
      <div class="btn-row">
        <button :disabled="motorBusy" @click="homeMotor">开始归零</button>
        <button :disabled="motorBusy" @click="stopHoming">停止归零</button>
      </div>
    </section>

    <section class="ctrl-group">
      <h4 class="group-title">定位</h4>
      <div class="field-list">
        <label class="field">
          <span class="field-label">目标位置 (steps)</span>
          <input type="number" v-model.number="motorTargetPos" />
        </label>
      </div>
      <button class="block" :disabled="motorBusy" @click="moveMotor">绝对定位</button>
    </section>

    <section class="ctrl-group">
      <h4 class="group-title">波长循环控制</h4>
      <p class="cycle-hint">
        设置 5 组波长对应的位置后启动；采集卡会先回零，再按间隔循环切换。
        XRT 为位置电机，滤光片为 EPOS2 电机。
      </p>
      <div class="cycle-table">
        <div class="cycle-head">
          <span>波长</span>
          <span>XRT 位置</span>
          <span>滤光片位置</span>
        </div>
        <div v-for="(target, index) in cycleTargets" :key="index" class="cycle-row">
          <span class="cycle-name">波长 {{ index + 1 }}</span>
          <input
            type="number"
            v-model.number="target.xrt"
            :disabled="cycleBusy || cycleEnabled"
          />
          <input
            type="number"
            v-model.number="target.epos2"
            min="0"
            :disabled="cycleBusy || cycleEnabled"
          />
        </div>
      </div>
      <label class="field">
        <span class="field-label">循环间隔 (s)</span>
        <input
          type="number"
          v-model.number="cycleInterval"
          min="1"
          max="255"
          :disabled="cycleBusy || cycleEnabled"
        />
      </label>
      <div class="btn-row">
        <button
          class="accent"
          :disabled="!props.connected || cycleBusy || cycleEnabled"
          @click="setMotorCycle(true)"
        >
          {{ cycleBusy ? "下发中..." : "启动循环" }}
        </button>
        <button
          :disabled="!props.connected || cycleBusy"
          @click="setMotorCycle(false)"
        >
          停止循环
        </button>
      </div>
      <p v-if="cycleStatusText" class="cycle-status" :class="{ warn: cycleStatusWarn }">
        {{ cycleStatusText }}
      </p>
    </section>
  </div>
</template>

<style scoped>
.cycle-hint {
  margin-bottom: 8px;
  font-size: 11px;
  line-height: 1.55;
  color: var(--text-tertiary);
}

.cycle-table {
  border: 1px solid var(--border-color);
  border-radius: var(--radius-sm);
  overflow: hidden;
}

.cycle-head,
.cycle-row {
  display: grid;
  grid-template-columns: 56px minmax(0, 1fr) minmax(0, 1fr);
  gap: 8px;
  align-items: center;
  padding: 6px 8px;
}

.cycle-head {
  border-bottom: 1px solid var(--border-color);
  background: var(--bg-inset);
  font-size: 10.5px;
  color: var(--text-tertiary);
}

.cycle-row + .cycle-row {
  border-top: 1px solid var(--border-color);
}

.cycle-name {
  font-size: 11.5px;
  color: var(--text-secondary);
  white-space: nowrap;
}

.cycle-row input {
  width: 100%;
  min-width: 0;
  height: 28px;
  padding: 0 8px;
  border: 1px solid var(--border-color);
  border-radius: var(--radius-xs);
  font-family: inherit;
  font-size: 12px;
  color: var(--text-primary);
  background: #fff;
}

.cycle-row input:focus {
  outline: none;
  border-color: var(--accent);
  box-shadow: 0 0 0 3px var(--accent-glow);
}

.cycle-row input:disabled {
  background: var(--bg-tertiary);
  color: var(--text-tertiary);
  cursor: not-allowed;
}

.cycle-status {
  margin-top: 8px;
  font-size: 11px;
  color: var(--text-secondary);
}

.cycle-status.warn {
  padding: 7px 9px;
  border: 1px solid #fde3b8;
  border-radius: var(--radius-sm);
  background: var(--warning-soft);
  color: var(--warning);
}
</style>
