import type { Metadata } from 'next';
import './globals.css';

export const metadata: Metadata = {
  title: 'CRUX — Crypto Bot Dashboard',
  description: 'Monitor Binance Spot portfolio balances, positions and risk controls.',
};

export default function RootLayout({
  children,
}: Readonly<{
  children: React.ReactNode;
}>) {
  return (
    <html lang="en">
      <body>{children}</body>
    </html>
  );
}
