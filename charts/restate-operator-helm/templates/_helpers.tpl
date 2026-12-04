{{- define "controller.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "controller.fullname" -}}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- $name | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "controller.labels" -}}
{{- include "controller.selectorLabels" . }}
app.kubernetes.io/name: {{ include "controller.name" . }}
app.kubernetes.io/version: {{ .Values.version | default .Chart.Version | quote }}
{{- end }}

{{- define "controller.selectorLabels" -}}
app: {{ include "controller.name" . }}
{{- end }}

{{- define "controller.tag" -}}
{{- .Values.version | default .Chart.Version }}
{{- end }}

{{/* The operator image: by digest when image.digest is set, else by the version tag. */}}
{{- define "controller.image" -}}
{{- $digest := .Values.image.digest | default "" -}}
{{- if $digest -}}
{{- if not (regexMatch "^sha256:[a-f0-9]{64}$" $digest) -}}
{{- fail (printf "image.digest must be sha256: and 64 lowercase hex digits, and it is %q" $digest) -}}
{{- end -}}
{{- .Values.image.repository }}@{{ $digest }}
{{- else -}}
{{- .Values.image.repository }}:{{ include "controller.tag" . }}
{{- end -}}
{{- end }}
