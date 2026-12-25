{{- define "ledge.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "ledge.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "ledge.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{ include "ledge.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "ledge.selectorLabels" -}}
app.kubernetes.io/name: {{ include "ledge.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/* Pod labels of CronJob pods (args: ctx, component). Deliberately not the
     selector labels: the Service and the PDB must not select job pods. */}}
{{- define "ledge.jobLabels" -}}
app.kubernetes.io/name: {{ include "ledge.name" .ctx }}-{{ .component }}
app.kubernetes.io/instance: {{ .ctx.Release.Name }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "ledge.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "ledge.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/* ServiceAccount annotations: serviceAccount.annotations plus workload identity. */}}
{{- define "ledge.serviceAccountAnnotations" -}}
{{- $a := deepCopy (.Values.serviceAccount.annotations | default dict) -}}
{{- with .Values.workloadIdentity.aws.roleArn }}
{{- $_ := set $a "eks.amazonaws.com/role-arn" . -}}
{{- end }}
{{- with .Values.workloadIdentity.azure.clientId }}
{{- $_ := set $a "azure.workload.identity/client-id" . -}}
{{- end }}
{{- with .Values.workloadIdentity.azure.tenantId }}
{{- $_ := set $a "azure.workload.identity/tenant-id" . -}}
{{- end }}
{{- toYaml $a -}}
{{- end -}}

{{/* ServiceAccount of the CronJobs: never the federated one. */}}
{{- define "ledge.jobsServiceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{ include "ledge.fullname" . }}-jobs
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "ledge.image" -}}
{{ .Values.image.repository }}:{{ .Values.image.tag | default .Chart.AppVersion }}
{{- end -}}

{{/* Environment shared by the server and the GC job. */}}
{{- define "ledge.s3Env" -}}
{{- with .Values.s3.endpoint }}
- name: AWS_ENDPOINT_URL
  value: {{ . | quote }}
{{- end }}
- name: AWS_REGION
  value: {{ .Values.s3.region | quote }}
- name: AWS_ALLOW_HTTP
  value: {{ .Values.s3.allowHttp | quote }}
{{- with .Values.s3.existingSecret }}
- name: AWS_ACCESS_KEY_ID
  valueFrom: {secretKeyRef: {name: {{ . }}, key: AWS_ACCESS_KEY_ID}}
- name: AWS_SECRET_ACCESS_KEY
  valueFrom: {secretKeyRef: {name: {{ . }}, key: AWS_SECRET_ACCESS_KEY}}
{{- end }}
{{- with .Values.azure.account }}
- name: AZURE_STORAGE_ACCOUNT_NAME
  value: {{ . | quote }}
{{- end }}
{{- with .Values.azure.existingSecret }}
- name: AZURE_STORAGE_ACCOUNT_KEY
  valueFrom: {secretKeyRef: {name: {{ . }}, key: AZURE_STORAGE_ACCOUNT_KEY}}
{{- end }}
{{- end -}}

{{/*
Whether merges are routed between replicas (design 0019): on by default when
there can be more than one replica. Empty means off.
*/}}
{{- define "ledge.routing" -}}
{{- if and .Values.routing.enabled (or .Values.autoscaling.enabled (gt (int .Values.replicaCount) 1)) -}}
true
{{- end -}}
{{- end }}
