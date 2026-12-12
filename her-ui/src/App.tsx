import React from 'react';
import { CommandPalette } from './components/CommandPalette';
import { readDesktopBearer } from './api/client';
import { Button, Callout, ConfirmModal, StickySaveBar, ToastHost } from './components/Primitives';
import { WorkbenchLayout } from './layouts/WorkbenchLayout';
import { AuditPage } from './pages/AuditPage';
import { BehaviorPage } from './pages/BehaviorPage';
import { ConversationsPage } from './pages/ConversationsPage';
import { LoginPage } from './pages/LoginPage';
import { MemoryPage } from './pages/MemoryPage';
import { ModelsPage } from './pages/ModelsPage';
import { OverviewPage } from './pages/OverviewPage';
import { PersonaPage } from './pages/PersonaPage';
import { RulesPage } from './pages/RulesPage';
import { SchedulePage } from './pages/SchedulePage';
import { SecurityPage } from './pages/SecurityPage';
import { SettingsPage } from './pages/SettingsPage';
import { SetupPage } from './pages/SetupPage';
import { SystemPage } from './pages/SystemPage';
import { ConsoleProvider, useConsole } from './stores/consoleStore';

const ConsoleRouter: React.FC = () => {
  const { page, authLoading, authStatus, refreshAuthAndShell } = useConsole();

  if (!authStatus && !readDesktopBearer()) {
    if (authLoading) return <div role="status">正在检查登录状态…</div>;
    return (
      <main className="p-4">
        <Callout
          role="alert"
          tone="danger"
          actions={<Button onClick={() => void refreshAuthAndShell()}>重试</Button>}
        >
          无法确认登录状态，请检查本地控制台连接。
        </Callout>
      </main>
    );
  }

  if (page === 'login') {
    return (
      <>
        <LoginPage />
        <ToastHost />
      </>
    );
  }

  if (page === 'setup') {
    return (
      <>
        <SetupPage />
        <ToastHost />
      </>
    );
  }

  return (
    <>
      <WorkbenchLayout>
        {page === 'overview' ? (
          <OverviewPage />
        ) : page === 'conversations' ? (
          <ConversationsPage />
        ) : page === 'persona' ? (
          <PersonaPage />
        ) : page === 'memory' ? (
          <MemoryPage />
        ) : page === 'rules' ? (
          <RulesPage />
        ) : page === 'behavior' ? (
          <BehaviorPage />
        ) : page === 'models' ? (
          <ModelsPage />
        ) : page === 'schedule' ? (
          <SchedulePage />
        ) : page === 'system' ? (
          <SystemPage />
        ) : page === 'security' ? (
          <SecurityPage />
        ) : page === 'settings' ? (
          <SettingsPage />
        ) : page === 'audit' ? (
          <AuditPage />
        ) : (
          <OverviewPage />
        )}
      </WorkbenchLayout>
      <StickySaveBar />
      <CommandPalette />
      <ConfirmModal />
      <ToastHost />
    </>
  );
};

export const App: React.FC = () => (
  <ConsoleProvider>
    <ConsoleRouter />
  </ConsoleProvider>
);

export default App;
