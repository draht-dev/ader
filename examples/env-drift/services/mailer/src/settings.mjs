const { SMTP_USER } = process.env;

export const settings = {
  smtp_user: SMTP_USER,
  smtp_password: process.env.SMTP_PASSWORD,
  mail_from: process.env["MAIL_FROM"],
};
