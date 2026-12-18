import { Disclosure } from '../../ui';

export function TrialFeedDisclosure({ language }: { language: 'zh' | 'en' }) {
  const zh = language === 'zh';
  return <Disclosure className="native-details" label={zh ? '模型信息来源' : 'Model information source'} language={language}>
    <p className="field-help">{zh ? '公告和模型资料来自服务提供的目录。此控制台无法修改自动获取设置。' : 'Announcements and model information come from the service catalog. Automatic retrieval settings are unavailable in this Console.'}</p>
  </Disclosure>;
}
