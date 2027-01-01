# Kubernetes depth & broader cloud/inventory host discovery

- Session: Linux
- Branch: `feat/k8s-and-cloud-discovery`
- State: in progress
- Started: 2026-04-20
- Replaces: Phase D / PR #16
- Follows: `docs/tracker/feat-serial-pro-tools.md`
- PR: pending

Implemented Kubernetes context & namespace switcher (scoped to NekoTerm without mutating global kubeconfig), live pod log tailing (`kubectl logs` in a Watch-Only local PTY tab with Follow/Timestamps/Previous/Tail options and `RestoreTarget::KubernetesLogs`), ephemeral localhost-only `kubectl port-forward` manager (`KubePortForwardManager` with process-group/Win32 Job Object teardown on app quit), and 5 opt-in host discovery providers (GCP Compute Engine, Azure VMs, pure-Rust static Ansible INI/YAML inventories, Proxmox VE REST API, NetBox REST API) with Vault/Keychain API token storage (`meta:discovery`) and dedicated `DiscoverySourcesDialog`.

## Follow-ups

- Windows ARM64 runtime verification of `kubectl port-forward` Job Object teardown and `gcloud.cmd` / `az.cmd` discovery fallback.
