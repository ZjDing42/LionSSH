import { computed, onUnmounted, ref, watch, type CSSProperties, type Ref } from 'vue';
import type { Profile } from './types';

const DRAG_THRESHOLD_PX = 4;
const SETTLE_DURATION_MS = 220;
const EDGE_SCROLL_PX = 36;

interface MeasuredItem {
  id: string;
  topOffset: number;
  height: number;
  slot: number;
  center: number;
}

interface PendingDrag {
  pointerId: number;
  profileId: string;
  fromIndex: number;
  startClientY: number;
  lastClientY: number;
}

interface ActiveSession {
  pointerId: number;
  profileId: string;
  fromIndex: number;
  startClientY: number;
  lastClientY: number;
  startScrollTop: number;
  items: MeasuredItem[];
}

interface DragState {
  phase: 'dragging' | 'settling';
  draggedId: string;
  fromIndex: number;
  toIndex: number;
  dragY: number;
  draggedSlot: number;
  draggedHeight: number;
  initialTopOffset: number;
  settleDeltaY: number;
}

/** Smooth pointer-driven vertical drag-to-reorder for sidebar server cards. */
export function useServerReorder(options: {
  listElement: Ref<HTMLElement | null>;
  profiles: Ref<Profile[]>;
  isDisabled: () => boolean;
  onCommit: (nextProfiles: Profile[], orderedIds: string[]) => void;
}) {
  const dragState = ref<DragState | null>(null);
  const isDragging = computed(() => dragState.value !== null);

  let pending: PendingDrag | null = null;
  let activeSession: ActiveSession | null = null;
  let attachedList: HTMLElement | null = null;
  let frameId = 0;
  let settleTimer = 0;
  let suppressTimer = 0;
  let suppressClick = false;

  function clearTimers() {
    if (frameId) {
      cancelAnimationFrame(frameId);
      frameId = 0;
    }
    if (settleTimer) {
      window.clearTimeout(settleTimer);
      settleTimer = 0;
    }
    if (suppressTimer) {
      window.clearTimeout(suppressTimer);
      suppressTimer = 0;
    }
  }

  function detachListeners() {
    window.removeEventListener('pointermove', onPointerMove);
    window.removeEventListener('pointerup', onPointerUp);
    window.removeEventListener('pointercancel', onPointerUp);
    window.removeEventListener('blur', onWindowBlur);
    window.removeEventListener('keydown', onKeyDown, true);
    if (attachedList) {
      attachedList.removeEventListener('scroll', updateDragPosition);
      attachedList = null;
    }
    document.documentElement.classList.remove('reordering-servers');
  }

  function resetImmediately() {
    clearTimers();
    detachListeners();
    pending = null;
    activeSession = null;
    suppressClick = false;
    dragState.value = null;
  }

  function updateDragPosition() {
    const listEl = options.listElement.value;
    if (!activeSession || !listEl) return;

    const { items, fromIndex, startClientY, lastClientY, startScrollTop, profileId } = activeSession;
    const first = items[0];
    const last = items[items.length - 1];
    const activeItem = items[fromIndex];
    if (!first || !last || !activeItem) return;

    const rawDeltaY = (lastClientY - startClientY) + (listEl.scrollTop - startScrollTop);
    const minDelta = -(activeItem.topOffset - first.topOffset) - 10;
    const maxDelta = ((last.topOffset + last.height) - (activeItem.topOffset + activeItem.height)) + 10;
    const dragY = Math.max(minDelta, Math.min(maxDelta, rawDeltaY));
    const draggedCenter = activeItem.center + dragY;

    let target = fromIndex;
    if (dragY > 0) {
      while (target < items.length - 1 && draggedCenter > items[target + 1].center) target += 1;
    } else if (dragY < 0) {
      while (target > 0 && draggedCenter < items[target - 1].center) target -= 1;
    }

    let settleDeltaY = 0;
    if (target > fromIndex) {
      for (let i = fromIndex + 1; i <= target; i += 1) settleDeltaY += items[i].slot;
    } else if (target < fromIndex) {
      for (let i = target; i < fromIndex; i += 1) settleDeltaY -= items[i].slot;
    }

    dragState.value = {
      phase: 'dragging',
      draggedId: profileId,
      fromIndex,
      toIndex: target,
      dragY,
      draggedSlot: activeItem.slot,
      draggedHeight: activeItem.height,
      initialTopOffset: activeItem.topOffset,
      settleDeltaY,
    };
  }

  function scrollFrame() {
    if (!activeSession) {
      frameId = 0;
      return;
    }
    const listEl = options.listElement.value;
    if (listEl) {
      const rect = listEl.getBoundingClientRect();
      let step = 0;
      if (activeSession.lastClientY > rect.bottom - EDGE_SCROLL_PX && listEl.scrollTop + listEl.clientHeight < listEl.scrollHeight) {
        const proximity = Math.min(EDGE_SCROLL_PX, activeSession.lastClientY - (rect.bottom - EDGE_SCROLL_PX));
        step = Math.min(12, Math.max(1, Math.ceil(proximity / 3)));
      } else if (activeSession.lastClientY < rect.top + EDGE_SCROLL_PX && listEl.scrollTop > 0) {
        const proximity = Math.min(EDGE_SCROLL_PX, (rect.top + EDGE_SCROLL_PX) - activeSession.lastClientY);
        step = -Math.min(12, Math.max(1, Math.ceil(proximity / 3)));
      }
      if (step !== 0) {
        listEl.scrollTop += step;
        updateDragPosition();
      }
    }
    frameId = requestAnimationFrame(scrollFrame);
  }

  function activateDrag() {
    const start = pending;
    const listEl = options.listElement.value;
    if (!start || !listEl) return;

    const elements = [...listEl.querySelectorAll<HTMLElement>('.server-item')];
    if (elements.length !== options.profiles.value.length || elements.length <= 1) {
      resetImmediately();
      return;
    }
    const profileAtIndex = options.profiles.value[start.fromIndex];
    if (!profileAtIndex || profileAtIndex.id !== start.profileId) {
      resetImmediately();
      return;
    }

    const listRect = listEl.getBoundingClientRect();
    const startScrollTop = listEl.scrollTop;
    const rects = elements.map(el => el.getBoundingClientRect());
    const items: MeasuredItem[] = rects.map((rect, idx) => {
      const topOffset = rect.top - listRect.top + startScrollTop;
      const nextRect = rects[idx + 1];
      const slot = nextRect ? nextRect.top - rect.top : rect.height + 5;
      return {
        id: options.profiles.value[idx].id,
        topOffset,
        height: rect.height,
        slot,
        center: topOffset + rect.height / 2,
      };
    });

    pending = null;
    suppressClick = true;
    activeSession = {
      pointerId: start.pointerId,
      profileId: start.profileId,
      fromIndex: start.fromIndex,
      startClientY: start.startClientY,
      lastClientY: start.lastClientY,
      startScrollTop,
      items,
    };

    attachedList = listEl;
    attachedList.addEventListener('scroll', updateDragPosition, { passive: true });
    document.documentElement.classList.add('reordering-servers');
    window.getSelection()?.removeAllRanges();
    updateDragPosition();
    frameId = requestAnimationFrame(scrollFrame);
  }

  function finishDrag(cancelled: boolean) {
    if (frameId) {
      cancelAnimationFrame(frameId);
      frameId = 0;
    }
    detachListeners();

    if (!activeSession || !dragState.value) {
      pending = null;
      activeSession = null;
      return;
    }

    const current = dragState.value;
    activeSession = null;
    if (suppressTimer) window.clearTimeout(suppressTimer);
    suppressTimer = window.setTimeout(() => {
      suppressTimer = 0;
      suppressClick = false;
    }, 120);

    const nextToIndex = cancelled ? current.fromIndex : current.toIndex;
    const nextSettleDeltaY = cancelled ? 0 : current.settleDeltaY;
    dragState.value = {
      ...current,
      phase: 'settling',
      toIndex: nextToIndex,
      settleDeltaY: nextSettleDeltaY,
    };

    const reducedMotion = typeof window !== 'undefined'
      && Boolean(window.matchMedia?.('(prefers-reduced-motion: reduce)').matches);
    const delay = reducedMotion ? 0 : SETTLE_DURATION_MS;

    settleTimer = window.setTimeout(() => {
      settleTimer = 0;
      const settled = dragState.value;
      dragState.value = null;
      if (!settled || cancelled || settled.toIndex === settled.fromIndex) return;
      const nextProfiles = [...options.profiles.value];
      const fromIdx = nextProfiles.findIndex(profile => profile.id === settled.draggedId);
      if (fromIdx < 0 || settled.toIndex < 0 || settled.toIndex >= nextProfiles.length) return;
      const [moved] = nextProfiles.splice(fromIdx, 1);
      nextProfiles.splice(settled.toIndex, 0, moved);
      options.onCommit(nextProfiles, nextProfiles.map(profile => profile.id));
    }, delay);
  }

  function onPointerMove(event: PointerEvent) {
    if (pending && event.pointerId === pending.pointerId) {
      pending.lastClientY = event.clientY;
      if (Math.abs(event.clientY - pending.startClientY) >= DRAG_THRESHOLD_PX) {
        activateDrag();
      }
      return;
    }
    if (activeSession && event.pointerId === activeSession.pointerId) {
      activeSession.lastClientY = event.clientY;
      updateDragPosition();
    }
  }

  function onPointerUp(event: PointerEvent) {
    if (pending && event.pointerId === pending.pointerId) {
      detachListeners();
      pending = null;
      return;
    }
    if (activeSession && event.pointerId === activeSession.pointerId) {
      finishDrag(event.type === 'pointercancel');
    }
  }

  function onWindowBlur() {
    finishDrag(true);
  }

  function onKeyDown(event: KeyboardEvent) {
    if (event.key === 'Escape' && activeSession) {
      event.preventDefault();
      event.stopPropagation();
      finishDrag(true);
    }
  }

  function startDrag(event: PointerEvent, profileId: string, index: number) {
    if (
      event.button !== 0 ||
      !event.isPrimary ||
      options.isDisabled() ||
      options.profiles.value.length <= 1 ||
      dragState.value ||
      pending
    ) {
      return;
    }
    pending = {
      pointerId: event.pointerId,
      profileId,
      fromIndex: index,
      startClientY: event.clientY,
      lastClientY: event.clientY,
    };
    window.addEventListener('pointermove', onPointerMove);
    window.addEventListener('pointerup', onPointerUp);
    window.addEventListener('pointercancel', onPointerUp);
    window.addEventListener('blur', onWindowBlur);
    window.addEventListener('keydown', onKeyDown, true);
  }

  function itemClasses(profileId: string) {
    const state = dragState.value;
    if (!state) return undefined;
    if (profileId === state.draggedId) {
      return {
        'is-dragging': state.phase === 'dragging',
        'is-settling': state.phase === 'settling',
      };
    }
    return {
      'is-reordering-sibling': state.phase === 'dragging' || state.phase === 'settling',
    };
  }

  function itemStyle(profileId: string, index: number): CSSProperties | undefined {
    const state = dragState.value;
    if (!state) return undefined;

    if (profileId === state.draggedId) {
      const offsetY = state.phase === 'dragging' ? state.dragY : state.settleDeltaY;
      return { translate: `0px ${offsetY}px` };
    }

    let shiftY = 0;
    if (state.fromIndex < state.toIndex && index > state.fromIndex && index <= state.toIndex) {
      shiftY = -state.draggedSlot;
    } else if (state.fromIndex > state.toIndex && index >= state.toIndex && index < state.fromIndex) {
      shiftY = state.draggedSlot;
    }
    return { translate: `0px ${shiftY}px` };
  }

  const dropSlotStyle = computed<CSSProperties | undefined>(() => {
    const state = dragState.value;
    if (!state) return undefined;
    return {
      translate: `0px ${state.initialTopOffset + state.settleDeltaY}px`,
      height: `${state.draggedHeight}px`,
    };
  });

  function consumeSuppressedClick(): boolean {
    if (!suppressClick) return false;
    suppressClick = false;
    return true;
  }

  watch(
    () => options.profiles.value.map(profile => profile.id).join('\0'),
    () => {
      if (dragState.value || pending) {
        resetImmediately();
      }
    },
  );

  onUnmounted(resetImmediately);

  return {
    isDragging,
    startDrag,
    itemClasses,
    itemStyle,
    dropSlotStyle,
    consumeSuppressedClick,
  };
}
