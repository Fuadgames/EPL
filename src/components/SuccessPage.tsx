import React, { useEffect, useState } from 'react';
import { useStore } from '../store/useStore';
import { auth } from '../firebase';
import { getAuthHeaders } from '../lib/authHeaders';

export default function SuccessPage() {
  const language = useStore(state => state.language);
  const [premiumCode, setPremiumCode] = useState('');
  const [status, setStatus] = useState<'verifying' | 'success' | 'error'>('verifying');
  const [errorMsg, setErrorMsg] = useState('');
  const setPremiumCodeGlobal = useStore(state => state.setPremiumCode);

  useEffect(() => {
    const query = new URLSearchParams(window.location.search);
    const session_id = query.get('session_id');
    const user_id = query.get('user_id');

    if (!session_id) {
      setStatus('error');
      setErrorMsg(language === 'ru' ? 'Идентификатор платежной сессии не найден.' : 'Missing payment session identifier.');
      return;
    }

    async function verify() {
      try {
        try {
          await (auth as any).authStateReady?.();
        } catch {}
        const headers = await getAuthHeaders();
        const url = `/api/verify-session?session_id=${encodeURIComponent(session_id || '')}&user_id=${encodeURIComponent(user_id || '')}`;
        const res = await fetch(url, { headers });
        const data = await res.json().catch(() => ({}));
        if (!res.ok || !data?.success) {
          setStatus('error');
          setErrorMsg(data?.error || (language === 'ru' ? 'Не удалось подтвердить платеж.' : 'Could not verify payment session.'));
          return;
        }
        if (data.premiumCode) {
          setPremiumCode(data.premiumCode);
          setPremiumCodeGlobal(data.premiumCode);
        }
        setStatus('success');
      } catch (e: any) {
        setStatus('error');
        setErrorMsg(e?.message || (language === 'ru' ? 'Ошибка проверки платежа.' : 'Payment verification error.'));
      }
    }

    verify();
  }, [setPremiumCodeGlobal, language]);

  return (
    <div className="flex flex-col items-center justify-center p-4 sm:p-8 h-[100dvh] text-center">
      {status === 'verifying' && (
        <p className="text-base font-medium text-zinc-400">
          {language === 'ru' ? 'Проверка платежа...' : 'Verifying payment session...'}
        </p>
      )}
      {status === 'error' && (
        <>
          <h1 className="text-xl sm:text-2xl font-bold text-red-400">
            {language === 'ru' ? 'Ошибка подтверждения покупки' : 'Verification Failed'}
          </h1>
          <p className="mt-2 text-sm text-zinc-400 max-w-md">{errorMsg}</p>
        </>
      )}
      {status === 'success' && (
        <>
          <h1 className="text-xl sm:text-2xl font-bold text-emerald-400">
            {language === 'ru' ? 'Покупка успешно завершена!' : 'Successfully Purchased!'}
          </h1>
          {premiumCode && (
            <div className="mt-4 p-4 bg-zinc-800 rounded">
              <p>{language === 'ru' ? 'Ваш одноразовый код премиума:' : 'Your one-time premium code:'}</p>
              <p className="text-xl font-bold font-mono text-emerald-500 mt-1">{premiumCode}</p>
            </div>
          )}
        </>
      )}
      <button
        onClick={() => { window.location.href = '/'; }}
        className="mt-6 px-5 py-2.5 rounded-lg bg-[#10B981] text-[#0A0C0E] font-semibold text-sm hover:opacity-90 transition-opacity cursor-pointer"
      >
        {language === 'ru' ? 'Вернуться в EPL Studio' : 'Back to EPL Studio'}
      </button>
    </div>
  );
}
