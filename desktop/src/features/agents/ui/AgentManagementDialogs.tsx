import * as React from "react";

import { useAgentManagement } from "@/features/agents/useAgentManagement";
import { AgentCardDialogs } from "./AgentCardViewerDialog";
import { AgentDialog } from "./AgentDialog";

/**
 * Global review surfaces opened by owned agents through the Buzz harness.
 *
 * Only the "update" review surface is offered here — lawyers using this
 * build cannot create new agents/personas from the UI, so an agent-initiated
 * "create" request has no dialog to land in. It is dismissed immediately
 * rather than left pending, which would otherwise block later requests
 * (only one request is held at a time; see useAgentManagement).
 */
export function AgentManagementDialogs() {
  const management = useAgentManagement();

  React.useEffect(() => {
    if (management.request?.action === "create") {
      management.dismiss();
    }
  }, [management.request, management.dismiss]);

  return (
    <>
      {management.request?.action === "update" ? (
        <AgentDialog
          description=""
          error={management.editError ? new Error(management.editError) : null}
          initialValues={management.editInitialValues}
          isPending={management.isPending}
          mode="definition-edit"
          onOpenChange={(open) => {
            if (!open) management.dismiss();
          }}
          onSubmit={management.submitUpdate}
          open
          runtimes={management.runtimes}
          runtimeCatalogStatus={management.runtimeCatalogStatus}
          submitLabel="Save changes"
          title="Edit agent"
        />
      ) : null}
      <AgentCardDialogs />
    </>
  );
}
