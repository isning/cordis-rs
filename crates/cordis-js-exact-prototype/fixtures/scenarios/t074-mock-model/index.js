export const inject = ['llm']

const reply = 'T074 model reply'

export async function apply(ctx, config) {
  const { LlmAdapter } = await import(config.llmModule)
  const adapter = new class extends LlmAdapter {
    providerInfo(provider) {
      return { id: provider, name: 'T074 deterministic model' }
    }
    listModels(provider) {
      return Promise.resolve([{ provider, id: 't074', name: 'T074 deterministic model' }])
    }
    resolveModel(provider, model) {
      return Promise.resolve({ provider, id: model, name: 'T074 deterministic model' })
    }
    async * stream(options) {
      if (config.failAfterAccept) throw new Error('T075 intentional model failure after prompt acceptance')
      const scriptedTool = config.scriptedTool
      if (scriptedTool && options.tools?.some(tool => tool.name === scriptedTool.name)) {
        const settled = options.messages.some(message =>
          (message.role === 'tool' || message.role === 'toolResult')
          && message.toolCallId === scriptedTool.callId)
        if (!settled) {
          const argumentsJson = JSON.stringify(scriptedTool.arguments)
          yield { type: 'block-start', index: 0, blockType: 'tool-call' }
          yield { type: 'tool-call-delta', index: 0, id: scriptedTool.callId, name: scriptedTool.name, argumentsDelta: argumentsJson.slice(0, 7) }
          yield { type: 'tool-call-delta', index: 0, id: scriptedTool.callId, argumentsDelta: argumentsJson.slice(7) }
          yield { type: 'block-end', index: 0, block: { type: 'tool-call', id: scriptedTool.callId, name: scriptedTool.name, arguments: argumentsJson } }
          yield { type: 'usage', usage: { inputTokens: 9, outputTokens: 3, totalTokens: 12 } }
          yield { type: 'finish', reason: { kind: 'tool-calls' } }
          return
        }
      }
      yield { type: 'block-start', index: 0, blockType: 'text' }
      yield { type: 'text-delta', index: 0, text: reply.slice(0, 5) }
      yield { type: 'text-delta', index: 0, text: reply.slice(5) }
      yield { type: 'block-end', index: 0, block: { type: 'text', text: reply } }
      yield { type: 'usage', usage: { inputTokens: 7, outputTokens: 4, totalTokens: 11 } }
      yield { type: 'finish', reason: { kind: 'stop' } }
    }
  }()
  ctx.effect(() => {
    return ctx.llm.registerAdapter(['t074'], adapter)
  }, 't074: deterministic model adapter')
}

export default apply
