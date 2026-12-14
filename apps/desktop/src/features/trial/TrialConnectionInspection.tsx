import { Dialog, Disclosure } from '../../ui';

export function TrialModelConnectionDetails({ language }: { language: 'zh' | 'en' }) {
  const t = (zh: string, en: string) => language === 'zh' ? zh : en;
  return <>
    <Disclosure label={t('选择已接入模型', 'Choose a connected model')} language={language}>
      <p>{t('从已保存的接入选择实际提供的模型。桌面端会重新核对所选接入与可用性。', 'Choose the actual model from a saved connection. Desktop rechecks the selected connection and its availability.')}</p>
    </Disclosure>
    <Disclosure label={t('新建 API 接入', 'Connect an API')} language={language}>
      <ol>
        <li>{t('选择服务。使用内置产品或在支持时选择自定义 API。', 'Choose service. Select a registered product or Custom API when offered.')}</li>
        <li>{t('配置连接。填写连接名称与所需的 API Key；自定义 API 还需填写 Base URL 和协议。', 'Configure. Enter a connection name and any required API key. For a custom API, also enter the Base URL and protocol.')}</li>
        <li>{t('选择模型。接入检查后选择可用的模型，保存连接，再将模型用于试用。特定产品的检查可能发送计费请求。', 'Choose models. After the connection check, select an available model, save the connection and use the model in the trial. Product-specific checks may send billable requests.')}</li>
      </ol>
    </Disclosure>
    <Disclosure label={t('复用本机订阅', 'Reuse a local subscription')} language={language}>
      <p>{t('桌面端读取本机订阅，完成所需的登录，再选择订阅中的模型。企业控制台无法扫描工作站订阅。', 'Desktop discovers local subscriptions, completes any required sign-in and lets you choose a model. The Enterprise Console cannot scan workstation subscriptions.')}</p>
    </Disclosure>
  </>;
}

export function TrialConnectionInspection({ kind, modelName, customDecision, language, onClose }: {
  kind: 'trial' | 'primary' | 'decision'; modelName?: string; customDecision: boolean; language: 'zh' | 'en'; onClose(): void;
}) {
  const t = (zh: string, en: string) => language === 'zh' ? zh : en;
  const title = kind === 'decision' ? customDecision ? t('接入自定义扩展', 'Connect custom extension') : t('添加决策模型', 'Add decision model')
    : kind === 'primary' ? t('主力模型接入', 'Primary model connection')
      : modelName ? t(`接入 ${modelName}`, `Connect ${modelName}`) : t('试用模型接入', 'Trial model connection');
  return <Dialog open title={title} closeLabel={t('返回试用', 'Back to trial')} onClose={onClose} className="trial-dialog"
    footer={<><button type="button" className="btn" onClick={onClose}>{t('返回试用', 'Back to trial')}</button><button type="button" className="btn btn-primary" disabled>{kind === 'decision' ? t('保存并测试', 'Save and test') : t('检查并继续', 'Check and continue')}</button></>}>
    <div className="trial-setup">
      <p className="field-help">{t('在 HiRoute Desktop 中配置并检查接入。控制台仅展示这些步骤。', 'Configure and check connections in HiRoute Desktop. This Console view shows the steps for inspection.')}</p>
      {kind === 'decision' ? <dl className="recommendation-review">
        <div><dt>{t('连接名称', 'Connection name')}</dt><dd>{t('在路由设置中识别此连接。', 'Identify this connection in route settings.')}</dd></div>
        {customDecision ? <>
          <div><dt>{t('完整接入点', 'Complete endpoint')}</dt><dd>{t('填写扩展接收 POST 请求的完整地址。', 'Enter the full URL that receives the extension’s POST requests.')}</dd></div>
          <div><dt>{t('认证方式', 'Authentication')}</dt><dd>{t('无需认证、Bearer Token 或自定义请求头。', 'No authentication, Bearer Token or a custom header.')}</dd></div>
        </> : <>
          <div><dt>{t('接入来源', 'Connection source')}</dt><dd>{t('复用已保存的 API 接入，或使用独立决策连接。', 'Reuse a saved API connection or create a dedicated decision connection.')}</dd></div>
          <div><dt>{t('模型与接入点', 'Model and endpoint')}</dt><dd>{t('选择协议和决策模型。独立连接需填写地址与 API Key。', 'Choose the protocol and decision model. A dedicated connection needs its endpoint and API key.')}</dd></div>
        </>}
      </dl> : <TrialModelConnectionDetails language={language} />}
    </div>
  </Dialog>;
}
