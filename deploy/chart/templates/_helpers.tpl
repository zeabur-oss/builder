{{- define "builder.labels" -}}
app.kubernetes.io/name: zeabur-builder
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.Version | replace "+" "_" | quote }}
{{- end }}

{{- define "builder.selector" -}}
app.kubernetes.io/name: zeabur-builder
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "builder.webhookPath" -}}
{{ .Values.webhooks.path | trimSuffix "/" }}
{{- end }}

{{- /* An image reference: repository@digest, else repository:tag, else repository:chart version. */ -}}
{{- define "builder.image" -}}
{{- $image := index . 0 -}}
{{- $chart := index . 1 -}}
{{- if $image.digest -}}
{{ $image.repository }}@{{ $image.digest }}
{{- else -}}
{{ $image.repository }}:{{ $image.tag | default $chart.Version }}
{{- end -}}
{{- end }}

{{- /* The Secret with the registry's CA, <namespace>/<name>, or nothing when the registry has a public CA. */ -}}
{{- define "builder.registryCA" -}}
{{- with .Values.registry.caSecretRef -}}
{{- if or .namespace .name -}}
{{ required "registry.caSecretRef.namespace is required with registry.caSecretRef.name" .namespace }}/{{ required "registry.caSecretRef.name is required with registry.caSecretRef.namespace" .name }}
{{- end -}}
{{- end -}}
{{- end }}

{{- /* A list of strings as a CEL list literal: ['a', 'b']. */ -}}
{{- define "builder.celList" -}}
{{- $items := list -}}
{{- range . }}{{ $items = append $items (printf "'%s'" .) }}{{ end -}}
[{{ join ", " $items }}]
{{- end }}

{{- /* The registry token key Secret as namespace/name. The chart fails without both fields. */ -}}
{{- define "builder.tokenKey" -}}
{{- $key := .Values.registry.tokenSecretRef -}}
{{ required "registry.tokenSecretRef.namespace is required: the Secret whose tls.key signs registry tokens" $key.namespace }}/{{ required "registry.tokenSecretRef.name is required: the Secret whose tls.key signs registry tokens" $key.name }}
{{- end }}

{{- /* An image reference with a tag and a digest: repository:tag@digest. Either one may be empty, not both. */ -}}
{{- define "builder.pinnedImage" -}}
{{- if not (or .tag .digest) -}}
{{- fail (printf "%s needs a tag or a digest" .repository) -}}
{{- end -}}
{{ .repository }}{{ if .tag }}:{{ .tag }}{{ end }}{{ if .digest }}@{{ .digest }}{{ end }}
{{- end }}
