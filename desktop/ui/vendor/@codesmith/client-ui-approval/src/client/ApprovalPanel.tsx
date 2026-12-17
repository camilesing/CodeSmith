/** Composer adapter for one pending tool-approval waterfall. */
import type { ApprovalComposerProps } from './contract/slots.ts'

/**
 * Render the shared card with the tool approval's decisions: allow once,
 * reject, and — outside the plan gate — allow always. The REPL offers no
 * remember-key at the plan gate either: a grant that outlived the plan it
 * answered would silence every revision of it.
 * @param props Selector-matched request and standard Slot props.
 * @returns The approval composer takeover.
 */
export function ApprovalPanel(props: ApprovalComposerProps) {
  const approval = props.matched
  const reason = approval.displayReason === undefined ? approval.reason : props.resolveReason(approval.displayReason)
  const onAlways = approval.toolName === 'exit_plan_mode' ? undefined : () => approval.answer('allowed-always')
  return props.renderFactorySlot('conversation.approval.card', {
    requestKey: approval.key,
    title: reason ?? props.t('escalation', { toolName: approval.toolName }),
    ...(approval.callId === undefined ? {} : { callId: approval.callId }),
    canAnswer: () => approval.answerable,
    onAllow: () => approval.answer('allowed-once'),
    onReject: () => approval.answer('rejected'),
    ...(onAlways === undefined ? {} : { onAlways }),
  })
}
