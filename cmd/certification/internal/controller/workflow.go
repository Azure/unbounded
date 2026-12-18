// Copyright (c) Microsoft Corporation.
// SPDX-License-Identifier: Apache-2.0

package controller

import (
	"bytes"
	"cmp"
	"compress/gzip"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"maps"
	"math"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	corev1 "k8s.io/api/core/v1"
	metav1 "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/runtime/schema"

	certv1 "github.com/Azure/unbounded/api/certification/v1alpha1"
)

const (
	kueueQueueNameLabel          = "kueue.x-k8s.io/queue-name"
	kueuePriorityClassLabel      = "kueue.x-k8s.io/priority-class"
	kueuePodGroupNameLabel       = "kueue.x-k8s.io/pod-group-name"
	kueuePodGroupTotalCountAnnot = "kueue.x-k8s.io/pod-group-total-count"
	participantIndexLabel        = "certification.unbounded-cloud.io/participant-index"
	defaultMasterPort            = "29500"
	hostNetworkPodSpecPatch      = `{"hostNetwork":true,"dnsPolicy":"ClusterFirstWithHostNet"}`
	maxCompressedNodesBytes      = 16 << 20
)

var (
	workflowGVK      = schema.GroupVersionKind{Group: "argoproj.io", Version: "v1alpha1", Kind: "Workflow"}
	argoNodePhases   = map[string]certv1.StagePhase{"": certv1.StagePhasePending, "Pending": certv1.StagePhasePending, "Running": certv1.StagePhaseRunning, "Succeeded": certv1.StagePhaseSucceeded, "Failed": certv1.StagePhaseFailed, "Skipped": certv1.StagePhaseSkipped, "Omitted": certv1.StagePhaseSkipped}
	stagePhaseRank   = map[certv1.StagePhase]int{certv1.StagePhasePending: 0, certv1.StagePhaseSkipped: 1, certv1.StagePhaseRunning: 2, certv1.StagePhaseSucceeded: 3, certv1.StagePhaseFailed: 4, certv1.StagePhaseError: 5}
	stageVerdictRank = map[certv1.StageVerdict]int{"": 0, certv1.StageVerdictPass: 1, certv1.StageVerdictSkipped: 2, certv1.StageVerdictFail: 3, certv1.StageVerdictError: 4}
)

func scriptConfigMapName(runName string) string   { return boundedDNSName(runName + "-scripts") }
func rendezvousServiceName(runName string) string { return boundedDNSName(runName + "-rdzv") }
func workflowName(runName string) string          { return boundedDNSName(runName + "-wf") }
func mapArgoNodePhase(phase string) certv1.StagePhase {
	return cmp.Or(argoNodePhases[phase], certv1.StagePhaseError)
}

func buildScriptConfigMap(run *certv1.CertificationRun) *corev1.ConfigMap {
	return &corev1.ConfigMap{
		ObjectMeta: metav1.ObjectMeta{
			Name: scriptConfigMapName(run.Name), Namespace: run.Namespace, Labels: map[string]string{RunNameLabel: labelSafeValue(run.Name), RunUIDLabel: string(run.UID)},
			OwnerReferences: []metav1.OwnerReference{*metav1.NewControllerRef(run, certv1.GroupVersion.WithKind("CertificationRun"))},
		},
		Data: run.Spec.Suite.Scripts,
	}
}

func buildRendezvousService(run *certv1.CertificationRun) *corev1.Service {
	return &corev1.Service{
		ObjectMeta: metav1.ObjectMeta{
			Name: rendezvousServiceName(run.Name), Namespace: run.Namespace,
			Labels:          map[string]string{RunNameLabel: labelSafeValue(run.Name), RunUIDLabel: string(run.UID)},
			OwnerReferences: []metav1.OwnerReference{*metav1.NewControllerRef(run, certv1.GroupVersion.WithKind("CertificationRun"))},
		},
		Spec: corev1.ServiceSpec{
			ClusterIP:                corev1.ClusterIPNone,
			PublishNotReadyAddresses: true,
			Selector:                 map[string]string{RunNameLabel: labelSafeValue(run.Name), RunUIDLabel: string(run.UID)},
		},
	}
}

func stageParticipantsFor(run *certv1.CertificationRun, stage certv1.CertificationStage) []certv1.Participant {
	if stage.Participants > 0 {
		return run.Spec.Participants[:min(int(stage.Participants), len(run.Spec.Participants))]
	}

	return run.Spec.Participants
}

func stageTaskNames(run *certv1.CertificationRun, stageIndex int, stage certv1.CertificationStage) []string {
	participants, base := stageParticipantsFor(run, stage), fmt.Sprintf("s%02d-%s", stageIndex, sanitizeTaskName(stage.Name))
	if len(participants) <= 1 {
		return []string{boundedDNSName(base)}
	}

	names := make([]string, len(participants))
	for i, p := range participants {
		names[i] = boundedDNSName(fmt.Sprintf("%s-p%d", base, p.Index))
	}

	return names
}

func buildWorkflow(run *certv1.CertificationRun, serviceAccount string) (*unstructured.Unstructured, error) {
	if err := certv1.ValidateSuiteSpec(&run.Spec.Suite); err != nil {
		return nil, fmt.Errorf("invalid suite spec: %w", err)
	}

	if len(run.Spec.Participants) == 0 {
		return nil, fmt.Errorf("run %s has no participants", run.Name)
	}

	entryTaskNames := make(map[string]string, len(run.Spec.Suite.Stages))
	for i, st := range run.Spec.Suite.Stages {
		entryTaskNames[st.Name] = boundedDNSName(fmt.Sprintf("s%02d-%s", i, sanitizeTaskName(st.Name)))
	}

	volumes := []any{map[string]any{"name": "results", "emptyDir": map[string]any{}}}
	if len(run.Spec.Suite.Scripts) > 0 {
		volumes = append(volumes, map[string]any{"name": "scripts", "configMap": map[string]any{"name": scriptConfigMapName(run.Name), "defaultMode": int64(0o555)}})
	}

	var hostPathSpecs, tasks []any

	needsSHM, hostPathVols, templates := false, map[string]string{}, []any{nil}
	for i, st := range run.Spec.Suite.Stages {
		needsSHM = needsSHM || st.Security.IPCLock
		for _, hp := range st.Security.HostPaths {
			if _, ok := hostPathVols[hp.Path]; !ok {
				hostPathVols[hp.Path] = fmt.Sprintf("hp-%d", len(hostPathVols))
				hostPathSpecs = append(hostPathSpecs, map[string]any{"name": hostPathVols[hp.Path], "hostPath": map[string]any{"path": hp.Path}})
			}
		}

		var depParts []string

		for _, dep := range st.DependsOn {
			format := "%[1]s.Succeeded"
			if dep.Condition == certv1.StageDependencyConditionCompleted {
				format = "(%[1]s.Succeeded || %[1]s.Failed || %[1]s.Errored || %[1]s.Skipped || %[1]s.Omitted)"
			}

			depParts = append(depParts, fmt.Sprintf(format, entryTaskNames[dep.Stage]))
		}

		participants, names, deps := stageParticipantsFor(run, st), stageTaskNames(run, i, st), strings.Join(depParts, " && ")
		tmplName := entryTaskNames[st.Name]

		templates = append(templates, buildStageTemplate(run, i, st, participants, tmplName, hostPathVols))
		if len(participants) <= 1 {
			p := participants[0]

			task := map[string]any{
				"name":     names[0],
				"template": tmplName,
				"arguments": map[string]any{"parameters": []any{
					map[string]any{"name": "nodeName", "value": p.NodeName},
					map[string]any{"name": "participantIndex", "value": strconv.Itoa(int(p.Index))},
					map[string]any{"name": "participantRole", "value": strings.ToLower(string(p.EffectiveRole()))},
				}},
			}
			if deps != "" {
				task["depends"] = deps
			}

			tasks = append(tasks, task)

			continue
		}
		// Wrap multi-participant stages in a per-stage sub-DAG with failFast=true so a crashed rank aborts peers immediately.
		groupTmplName := boundedDNSName(tmplName + "-group")

		subTasks := make([]any, len(participants))
		for j, p := range participants {
			subTasks[j] = map[string]any{
				"name":     names[j],
				"template": tmplName,
				"arguments": map[string]any{"parameters": []any{
					map[string]any{"name": "nodeName", "value": p.NodeName},
					map[string]any{"name": "participantIndex", "value": strconv.Itoa(int(p.Index))},
					map[string]any{"name": "participantRole", "value": strings.ToLower(string(p.EffectiveRole()))},
				}},
			}
		}

		templates = append(templates, map[string]any{"name": groupTmplName, "dag": map[string]any{"failFast": true, "tasks": subTasks}})

		groupTask := map[string]any{"name": tmplName, "template": groupTmplName}
		if deps != "" {
			groupTask["depends"] = deps
		}

		tasks = append(tasks, groupTask)
	}

	if needsSHM {
		volumes = append(volumes, map[string]any{"name": "shared-memory", "emptyDir": map[string]any{"medium": "Memory", "sizeLimit": "1Gi"}})
	}

	volumes = append(volumes, hostPathSpecs...)
	templates[0] = map[string]any{"name": "certification-suite", "dag": map[string]any{"failFast": false, "tasks": tasks}}

	spec := map[string]any{
		"activeDeadlineSeconds":        int64(certv1.DeriveSuiteDeadline(run.Spec.Suite.Stages).Seconds()),
		"automountServiceAccountToken": true,
		"entrypoint":                   "certification-suite",
		"podGC":                        map[string]any{"strategy": "OnWorkflowSuccess"},
		"volumes":                      volumes,
		"templates":                    templates,
	}
	if serviceAccount != "" {
		spec["serviceAccountName"] = serviceAccount
	}

	wf := &unstructured.Unstructured{Object: map[string]any{
		"apiVersion": workflowGVK.GroupVersion().String(), "kind": workflowGVK.Kind, "spec": spec,
		"metadata": map[string]any{"name": workflowName(run.Name), "namespace": run.Namespace, "labels": map[string]any{RunNameLabel: labelSafeValue(run.Name), RunUIDLabel: string(run.UID)}},
	}}
	wf.SetOwnerReferences([]metav1.OwnerReference{*metav1.NewControllerRef(run, certv1.GroupVersion.WithKind("CertificationRun"))})

	return wf, nil
}

func buildStageTemplate(run *certv1.CertificationRun, stageIndex int, stage certv1.CertificationStage, participants []certv1.Participant, templateName string, hostPathVolumes map[string]string) map[string]any {
	participantCount := len(participants)

	nodeNames := make([]string, participantCount)
	for i, p := range participants {
		nodeNames[i] = p.NodeName
	}

	env := []any{
		map[string]any{"name": "CERTIFICATION_RESULTS_DIR", "value": "/results"},
		map[string]any{"name": "CERTIFICATION_RUN_NAME", "value": run.Name},
		map[string]any{"name": "CERTIFICATION_STAGE_NAME", "value": stage.Name},
		map[string]any{"name": "CERTIFICATION_NODE_NAME", "value": "{{inputs.parameters.nodeName}}"},
		map[string]any{"name": "CERTIFICATION_PARTICIPANT_INDEX", "value": "{{inputs.parameters.participantIndex}}"},
		map[string]any{"name": "CERTIFICATION_PARTICIPANT_COUNT", "value": strconv.Itoa(participantCount)},
		map[string]any{"name": "CERTIFICATION_PARTICIPANT_ROLE", "value": "{{inputs.parameters.participantRole}}"},
		map[string]any{"name": "CERTIFICATION_PARTICIPANTS", "value": strings.Join(nodeNames, ",")},
	}
	if run.Spec.TopologyGroup != "" {
		env = append(env, map[string]any{"name": "CERTIFICATION_TOPOLOGY_GROUP", "value": run.Spec.TopologyGroup})
	}

	rdzvSvc := rendezvousServiceName(run.Name)

	if participantCount > 1 {
		peerHosts := make([]string, participantCount)
		allHaveIP := stage.Security.HostNetwork

		for _, p := range participants {
			if p.NodeIP == "" {
				allHaveIP = false
			}
		}

		for i, p := range participants {
			if allHaveIP {
				peerHosts[i] = p.NodeIP
			} else {
				peerHosts[i] = fmt.Sprintf("p%d.%s.%s.svc.cluster.local", p.Index, rdzvSvc, run.Namespace)
			}
		}

		masterAddr := peerHosts[0]
		if stage.Security.HostNetwork && participants[0].NodeIP != "" {
			masterAddr = participants[0].NodeIP
		}

		if _, ok := stage.Env["MASTER_ADDR"]; !ok {
			env = append(env, map[string]any{"name": "MASTER_ADDR", "value": masterAddr})
		}

		if _, ok := stage.Env["MASTER_PORT"]; !ok {
			env = append(env, map[string]any{"name": "MASTER_PORT", "value": defaultMasterPort})
		}

		env = append(env, map[string]any{"name": "CERTIFICATION_PEER_HOSTS", "value": strings.Join(peerHosts, ",")})
	}

	if _, ok := stage.Env["EXPECTED_GPU_COUNT"]; !ok {
		if lim, req := stage.Resources.Limits["nvidia.com/gpu"], stage.Resources.Requests["nvidia.com/gpu"]; max(lim.Value(), req.Value()) > 0 {
			env = append(env, map[string]any{"name": "EXPECTED_GPU_COUNT", "value": strconv.FormatInt(cmp.Or(max(lim.Value(), 0), req.Value()), 10)})
		}
	}

	for _, k := range slices.Sorted(maps.Keys(stage.Env)) {
		if k != "CERTIFICATION_RESULTS_DIR" {
			env = append(env, map[string]any{"name": k, "value": stage.Env[k]})
		}
	}

	mounts := []any{map[string]any{"name": "results", "mountPath": "/results"}}

	container := map[string]any{"image": stage.Image, "env": env}
	if stage.Script != "" {
		mounts = append(mounts, map[string]any{"name": "scripts", "mountPath": "/certification/scripts", "readOnly": true})

		if strings.HasSuffix(stage.Script, ".py") {
			container["command"] = []any{"python3", "/certification/scripts/" + stage.Script}
		} else {
			container["command"] = []any{"/bin/sh", "-c", `exec "$(command -v bash || echo /bin/sh)" "$@"`, "_", "/certification/scripts/" + stage.Script}
		}
	} else if len(stage.Command) > 0 {
		container["command"] = toAnySlice(stage.Command)
	}

	if len(stage.Args) > 0 {
		container["args"] = toAnySlice(stage.Args)
	}

	s, sec := stage.Security, map[string]any{}
	if s.Privileged {
		sec["privileged"] = true
	} else {
		sec["allowPrivilegeEscalation"] = false
		sec["seccompProfile"] = map[string]any{"type": "RuntimeDefault"}

		caps := map[string]any{"drop": []any{"ALL"}}
		if s.IPCLock {
			caps["add"] = []any{"IPC_LOCK"}
		}

		sec["capabilities"] = caps
	}

	if s.IPCLock {
		mounts = append(mounts, map[string]any{"name": "shared-memory", "mountPath": "/dev/shm"})

		if s.Privileged {
			sec["capabilities"] = map[string]any{"add": []any{"IPC_LOCK"}}
		}
	}

	if s.RunAsRoot {
		sec["runAsUser"] = int64(0)
	}

	container["securityContext"] = sec

	for _, hp := range stage.Security.HostPaths {
		mounts = append(mounts, map[string]any{"name": hostPathVolumes[hp.Path], "mountPath": hp.MountPath, "readOnly": hp.ReadOnly})
	}

	container["volumeMounts"] = mounts

	if res := map[string]any{}; len(stage.Resources.Requests)+len(stage.Resources.Limits) > 0 {
		for name, rl := range map[string]corev1.ResourceList{"requests": stage.Resources.Requests, "limits": stage.Resources.Limits} {
			if m := make(map[string]any, len(rl)); len(rl) > 0 {
				for k, q := range rl {
					m[string(k)] = q.String()
				}

				res[name] = m
			}
		}

		container["resources"] = res
	}

	podLabels := map[string]any{RunNameLabel: labelSafeValue(run.Name), RunUIDLabel: string(run.UID), StageNameLabel: stage.Name}
	if participantCount > 1 {
		podLabels[participantIndexLabel] = "{{inputs.parameters.participantIndex}}"
	}

	metadata := map[string]any{"labels": podLabels}
	if k := run.Spec.Suite.Kueue; k != nil && k.LocalQueue != "" {
		podLabels[kueueQueueNameLabel] = k.LocalQueue
		if k.WorkloadPriorityClass != "" {
			podLabels[kueuePriorityClassLabel] = k.WorkloadPriorityClass
		}

		if participantCount > 1 {
			podLabels[kueuePodGroupNameLabel] = boundedDNSName(fmt.Sprintf("%s-s%02d-%s", run.Name, stageIndex, sanitizeTaskName(stage.Name)))
			metadata["annotations"] = map[string]any{kueuePodGroupTotalCountAnnot: strconv.Itoa(participantCount)}
		}
	}

	tmpl := map[string]any{
		"name": templateName, "activeDeadlineSeconds": int64(stage.EffectiveTimeout().Seconds()),
		"inputs":   map[string]any{"parameters": []any{map[string]any{"name": "nodeName"}, map[string]any{"name": "participantIndex"}, map[string]any{"name": "participantRole"}}},
		"metadata": metadata, "nodeSelector": map[string]any{corev1.LabelHostname: "{{inputs.parameters.nodeName}}"}, "container": container,
		"tolerations": []any{
			map[string]any{"operator": "Exists", "effect": "NoSchedule"},
			map[string]any{"operator": "Exists", "effect": "PreferNoSchedule"},
			map[string]any{"key": "nvidia.com/gpu", "operator": "Exists"},
		},
		"outputs": map[string]any{"parameters": []any{
			map[string]any{"name": "verdict", "valueFrom": map[string]any{"path": "/results/verdict", "default": ""}},
			map[string]any{"name": "reason", "valueFrom": map[string]any{"path": "/results/reason", "default": ""}},
			map[string]any{"name": "measurements", "valueFrom": map[string]any{"path": "/results/measurements.json", "default": "{}"}},
		}},
	}
	if stage.Security.HostNetwork {
		tmpl["podSpecPatch"] = hostNetworkPodSpecPatch
	} else if participantCount > 1 {
		tmpl["podSpecPatch"] = fmt.Sprintf(`{"hostname":"p{{inputs.parameters.participantIndex}}","subdomain":%q}`, rdzvSvc)
	}

	if stage.Retries > 0 {
		tmpl["retryStrategy"] = map[string]any{"limit": int64(stage.Retries)}
	}

	return tmpl
}

func toAnySlice(values []string) []any {
	out := make([]any, len(values))
	for i, v := range values {
		out[i] = v
	}

	return out
}

// extractWorkflowNodes reads status.nodes or falls back to decoding base64+gzip status.compressedNodes.
func extractWorkflowNodes(workflow *unstructured.Unstructured) map[string]any {
	if nodesMap, found, err := unstructured.NestedMap(workflow.Object, "status", "nodes"); err == nil && found && len(nodesMap) > 0 {
		return nodesMap
	}

	if compressed, found, err := unstructured.NestedString(workflow.Object, "status", "compressedNodes"); err == nil && found && compressed != "" {
		if raw, err := base64.StdEncoding.DecodeString(compressed); err == nil {
			if gz, err := gzip.NewReader(bytes.NewReader(raw)); err == nil {
				defer func() { _ = gz.Close() }() //nolint:errcheck // best-effort close of read-only gzip stream

				var decoded map[string]any
				if json.NewDecoder(io.LimitReader(gz, maxCompressedNodesBytes)).Decode(&decoded) == nil {
					return decoded
				}
			}
		}
	}

	return nil
}

// parseWorkflowStages reads Argo Workflow status.nodes (or compressedNodes) and computes stage statuses + overall run verdict.
func parseWorkflowStages(workflow *unstructured.Unstructured, run *certv1.CertificationRun, terminal bool) ([]certv1.StageStatus, certv1.RunPhase) {
	nodesMap := extractWorkflowNodes(workflow)

	taskResults, _, trErr := unstructured.NestedMap(workflow.Object, "status", "taskResultsCompletionStatus")
	if trErr != nil {
		taskResults = nil
	}

	wfPhase, _, phErr := unstructured.NestedString(workflow.Object, "status", "phase")
	if phErr != nil {
		wfPhase = ""
	}

	statuses, worstReq := make([]certv1.StageStatus, len(run.Spec.Suite.Stages)), certv1.StageVerdictPass
	for i, stage := range run.Spec.Suite.Stages {
		statuses[i] = evaluateStageFromNodes(stage, stageParticipantsFor(run, stage), stageTaskNames(run, i, stage), nodesMap, taskResults, terminal)
		if v := cmp.Or(statuses[i].Verdict, certv1.StageVerdictError); !stage.Optional && terminal && stageVerdictRank[v] > stageVerdictRank[worstReq] {
			worstReq = v
		}
	}

	switch {
	case !terminal:
		return statuses, certv1.RunPhaseRunning
	case worstReq == certv1.StageVerdictError || (worstReq != certv1.StageVerdictFail && wfPhase == "Error"):
		return statuses, certv1.RunPhaseError
	case worstReq == certv1.StageVerdictFail || worstReq == certv1.StageVerdictSkipped:
		return statuses, certv1.RunPhaseFailed
	default:
		return statuses, certv1.RunPhaseSucceeded
	}
}

func evaluateStageFromNodes(stage certv1.CertificationStage, participants []certv1.Participant, taskNames []string, nodesMap, taskResults map[string]any, terminal bool) certv1.StageStatus {
	status := certv1.StageStatus{Name: stage.Name, Phase: certv1.StagePhasePending}
	found, allFoundSkipped, anyStarted, anyIncomplete, assertionIdx := 0, true, false, false, map[string]int{}
	recordParticipants := len(taskNames) > 1 && len(participants) == len(taskNames)

	var partStatuses []certv1.ParticipantStageStatus
	if recordParticipants {
		partStatuses = make([]certv1.ParticipantStageStatus, 0, len(participants))
	}

	for idx, tName := range taskNames {
		nodeID, node, retryActive := findTaskNode(nodesMap, tName)
		if node == nil {
			if recordParticipants {
				part := participants[idx]

				ps := certv1.ParticipantStageStatus{Index: part.Index, NodeName: part.NodeName, Role: part.EffectiveRole(), Phase: certv1.StagePhasePending}
				if terminal {
					ps.Phase, ps.Verdict, ps.Reason = certv1.StagePhaseSkipped, certv1.StageVerdictSkipped, "StageNotExecuted"
				}

				partStatuses = append(partStatuses, ps)
			}

			continue
		}

		found++
		p := parseNodeStageStatus(stage, nodeID, node, retryActive, taskResults, terminal)

		if recordParticipants {
			part := participants[idx]
			partStatuses = append(partStatuses, certv1.ParticipantStageStatus{
				Index: part.Index, NodeName: part.NodeName, Role: part.EffectiveRole(),
				Phase: p.Phase, Verdict: p.Verdict, Reason: p.Reason, Message: p.Message,
				ExitCode: p.ExitCode, Measurements: maps.Clone(p.Measurements), Assertions: slices.Clone(p.Assertions),
			})
		}

		allFoundSkipped = allFoundSkipped && p.Phase == certv1.StagePhaseSkipped
		anyStarted = anyStarted || p.Phase != certv1.StagePhasePending || p.StartedAt != nil

		anyIncomplete = anyIncomplete || p.Phase == certv1.StagePhasePending || p.Phase == certv1.StagePhaseRunning || (!terminal && p.Verdict == "")
		if p.StartedAt != nil && (status.StartedAt == nil || p.StartedAt.Before(status.StartedAt)) {
			status.StartedAt = p.StartedAt
		}

		if p.FinishedAt != nil && (status.FinishedAt == nil || status.FinishedAt.Before(p.FinishedAt)) {
			status.FinishedAt = p.FinishedAt
		}

		if stagePhaseRank[p.Phase] >= stagePhaseRank[status.Phase] {
			status.Phase = p.Phase
		}

		switch cmp.Compare(stageVerdictRank[p.Verdict], stageVerdictRank[status.Verdict]) {
		case 1:
			status.Verdict, status.Reason, status.Message, status.ExitCode = p.Verdict, p.Reason, p.Message, p.ExitCode
		case 0:
			status.Reason, status.Message, status.ExitCode = cmp.Or(status.Reason, p.Reason), cmp.Or(status.Message, p.Message), cmp.Or(status.ExitCode, p.ExitCode)
		}

		for _, a := range p.Assertions {
			if idx, ok := assertionIdx[a.Name]; !ok {
				assertionIdx[a.Name], status.Assertions = len(status.Assertions), append(status.Assertions, a)
			} else if prev := status.Assertions[idx]; !a.Passed && (prev.Passed || (prev.Message == "" && a.Message != "")) {
				status.Assertions[idx] = a
			}
		}

		if status.Measurements == nil {
			status.Measurements = maps.Clone(p.Measurements)
		} else {
			maps.Copy(status.Measurements, p.Measurements)
		}
	}

	if recordParticipants {
		status.Participants = partStatuses
	}

	switch {
	case !terminal && (found < len(taskNames) || anyIncomplete):
		status.Phase, status.Verdict, status.Reason, status.Message, status.ExitCode, status.FinishedAt, status.Assertions = certv1.StagePhasePending, "", "", "", nil, nil, nil
		if anyStarted {
			status.Phase = certv1.StagePhaseRunning
		}
	case terminal && (found == 0 || (found < len(taskNames) && allFoundSkipped)):
		status.Phase, status.Verdict, status.Reason = certv1.StagePhaseSkipped, certv1.StageVerdictSkipped, cmp.Or(status.Reason, "StageNotExecuted")
	case terminal && found < len(taskNames):
		if status.Verdict != certv1.StageVerdictError {
			status.Verdict, status.Reason, status.Message = certv1.StageVerdictError, cmp.Or(status.Reason, "ParticipantNotExecuted"), cmp.Or(status.Message, "one or more participants did not execute")
		}

		status.Phase = certv1.StagePhaseError
	case terminal && status.Verdict == certv1.StageVerdictSkipped && status.Phase != certv1.StagePhaseSkipped:
		status.Phase = certv1.StagePhaseSkipped
	}

	return status
}

func retrySuffixIndex(displayName, taskName string) int {
	raw, ok := strings.CutPrefix(displayName, taskName+"(")
	if n, err := strconv.Atoi(strings.TrimSuffix(raw, ")")); ok && strings.HasSuffix(raw, ")") && err == nil && n >= 0 {
		return n
	}

	return -1
}

func findTaskNode(nodesMap map[string]any, taskName string) (string, map[string]any, bool) {
	nodeIDs := slices.Sorted(maps.Keys(nodesMap))
	for _, id := range nodeIDs {
		node, ok := nodesMap[id].(map[string]any)
		if !ok || stringField(node, "type") != "Retry" || (stringField(node, "displayName") != taskName && stringField(node, "templateName") != taskName) {
			continue
		}

		rp := mapArgoNodePhase(stringField(node, "phase"))
		retryActive := rp == certv1.StagePhasePending || rp == certv1.StagePhaseRunning

		children, ok := node["children"].([]any)
		if !ok {
			children = nil
		}

		var childIDs []string

		for _, rawID := range children {
			if childID, ok := rawID.(string); ok && childID != "" {
				childIDs = append(childIDs, childID)
			}
		}

		if childID, child := findBestPodNode(nodesMap, childIDs, taskName); child != nil {
			return childID, child, retryActive
		}

		if childID, child := findBestPodNode(nodesMap, nodeIDs, taskName); child != nil {
			return childID, child, retryActive
		}

		return id, node, retryActive
	}

	bestID, bestNode := findBestPodNode(nodesMap, nodeIDs, taskName)

	return bestID, bestNode, false
}

func findBestPodNode(nodesMap map[string]any, sortedIDs []string, taskName string) (bestID string, best map[string]any) {
	var bestStarted time.Time

	bestPod, bestSuffix := 0, -1

	for _, id := range sortedIDs {
		node, ok := nodesMap[id].(map[string]any)
		nodeType, displayName := stringField(node, "type"), stringField(node, "displayName")

		podRank, suffix := 0, retrySuffixIndex(displayName, taskName)
		if nodeType == "Pod" {
			podRank = 1
		}

		if !ok || nodeType == "Retry" || (displayName != taskName && (podRank != 1 || (stringField(node, "templateName") != taskName && suffix < 0))) {
			continue
		}

		if started := parseRFC3339(stringField(node, "startedAt")); best == nil || cmp.Or(cmp.Compare(podRank, bestPod), cmp.Compare(suffix, bestSuffix), started.Compare(bestStarted), cmp.Compare(id, bestID)) > 0 {
			bestID, best, bestPod, bestSuffix, bestStarted = id, node, podRank, suffix, started
		}
	}

	return bestID, best
}

func parseNodeStageStatus(stage certv1.CertificationStage, nodeID string, node map[string]any, retryActive bool, taskResults map[string]any, terminal bool) certv1.StageStatus {
	exitCode, params := extractNodeOutputs(node)

	status := certv1.StageStatus{
		Name: stage.Name, Phase: mapArgoNodePhase(stringField(node, "phase")),
		Reason: boundedText(params["reason"], 128), Message: boundedText(stringField(node, "message"), 512),
		ExitCode: exitCode, StartedAt: parseMetaTime(node, "startedAt"), FinishedAt: parseMetaTime(node, "finishedAt"),
		Measurements: decodeMeasurementsJSON(params["measurements"]),
	}
	if unsynced := nodeID != "" && taskResults[nodeID] == false; !terminal && (retryActive || unsynced) {
		if !retryActive || status.Phase != certv1.StagePhasePending {
			status.Phase = certv1.StagePhaseRunning
		}

		status.FinishedAt, status.Verdict = nil, ""

		return status
	}

	nodeDone := status.Phase != certv1.StagePhasePending && status.Phase != certv1.StagePhaseRunning
	if !nodeDone && !terminal {
		return status
	}

	if status.Phase == certv1.StagePhaseSkipped {
		status.Verdict = certv1.StageVerdictSkipped
		return status
	}

	errored := status.Phase == certv1.StagePhaseError || !nodeDone
	if len(stage.Assertions) > 0 && (!errored || len(status.Measurements) > 0) {
		status.Assertions = certv1.EvaluateAssertions(stage.Assertions, status.Measurements)
	}

	if errored {
		status.Phase, status.Verdict = certv1.StagePhaseError, certv1.StageVerdictError
		return status
	}

	assertionsPassed := true

	for _, a := range status.Assertions {
		if !a.Passed {
			assertionsPassed, status.Message = false, cmp.Or(status.Message, boundedText(fmt.Sprintf("assertion %s failed: %s", a.Name, a.Message), 512))
		}
	}

	switch sv := strings.ToLower(params["verdict"]); {
	case sv == "inconclusive" || sv == "error":
		status.Phase, status.Verdict = certv1.StagePhaseError, certv1.StageVerdictError
	case sv != "fail" && sv != "failed" && status.Phase == certv1.StagePhaseSucceeded && assertionsPassed:
		status.Verdict = certv1.StageVerdictPass
	default:
		status.Phase, status.Verdict = certv1.StagePhaseFailed, certv1.StageVerdictFail
	}

	return status
}

func parseMetaTime(node map[string]any, key string) *metav1.Time {
	if t := parseRFC3339(stringField(node, key)); !t.IsZero() {
		return new(metav1.NewTime(t))
	}

	return nil
}

func extractNodeOutputs(node map[string]any) (exitCode *int32, params map[string]string) {
	outputs, ok := node["outputs"].(map[string]any)
	if !ok {
		return nil, map[string]string{}
	}

	if code, err := strconv.ParseInt(stringField(outputs, "exitCode"), 10, 32); err == nil {
		exitCode = new(int32(code))
	}

	rawParams, ok := outputs["parameters"].([]any)
	if !ok {
		rawParams = nil
	}

	params = make(map[string]string, len(rawParams))
	for _, item := range rawParams {
		if pm, ok := item.(map[string]any); ok && stringField(pm, "name") != "" {
			params[stringField(pm, "name")] = strings.TrimSpace(stringField(pm, "value"))
		}
	}

	return exitCode, params
}

func decodeMeasurementsJSON(raw string) map[string]certv1.TypedValue {
	dec := json.NewDecoder(strings.NewReader(raw))
	dec.UseNumber()

	var payload map[string]any
	if dec.Decode(&payload) != nil {
		return nil
	}

	out := make(map[string]certv1.TypedValue, len(payload))
	for k, v := range payload {
		switch val := v.(type) {
		case bool:
			out[k] = certv1.TypedValue{Type: certv1.TypedValueTypeBoolean, BooleanValue: &val}
		case string:
			out[k] = certv1.TypedValue{Type: certv1.TypedValueTypeString, StringValue: &val}
		case json.Number:
			if iv, err := val.Int64(); err == nil && !strings.ContainsAny(val.String(), ".eE") {
				out[k] = certv1.TypedValue{Type: certv1.TypedValueTypeInteger, IntegerValue: &iv}
			} else if fv, err := val.Float64(); err == nil && !math.IsNaN(fv) && !math.IsInf(fv, 0) {
				if dec := strconv.FormatFloat(fv, 'f', -1, 64); len(dec) <= certv1.MaxDecimalLength {
					out[k] = certv1.TypedValue{Type: certv1.TypedValueTypeDecimal, DecimalValue: &dec}
				}
			}
		}
	}

	if len(out) == 0 {
		return nil
	}

	return out
}

func stringField(m map[string]any, key string) string {
	v, ok := m[key].(string)
	if !ok {
		return ""
	}

	return v
}

func parseRFC3339(raw string) time.Time {
	t, err := time.Parse(time.RFC3339, raw)
	if err != nil {
		return time.Time{}
	}

	return t
}

func boundedText(value string, maxLen int) string {
	value = strings.TrimSpace(value)
	if len(value) <= maxLen {
		return value
	}

	for i, r := range value {
		if i+utf8.RuneLen(r) > maxLen {
			return value[:i]
		}
	}

	return ""
}
